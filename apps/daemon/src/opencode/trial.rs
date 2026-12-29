//! OpenCode v2.5.1 bindings for the foreground Windows trial.
use super::*;
use serde_json::json;

pub(super) fn http_error(status: u16, path: &str, get: bool) -> AdapterError {
    match status {
        401 | 403 => AdapterError::LoginUnavailable("local".into()),
        429 => AdapterError::RateLimited,
        404 if get
            && path
                .strip_prefix("/api/session/")
                .is_some_and(valid_session_id) =>
        {
            AdapterError::SessionNotOwned("trial".into())
        }
        _ => AdapterError::Protocol("unverified local response".into()),
    }
}

pub(super) fn denied() -> Value {
    json!([{"action":"*","resource":"*","effect":"deny"}])
}

pub(super) fn catalog(response: &Value) -> Result<Vec<ModelOption>, AdapterError> {
    use crate::adapter::{NativeModelEntry, project_model_for_tool};
    let invalid = || AdapterError::Protocol("invalid model catalog".into());
    let list = response
        .as_array()
        .or_else(|| response["data"].as_array())
        .ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for raw in list.iter().filter(|entry| entry["providerID"] == "litellm") {
        let mut model = parse_model_option(raw).ok_or_else(invalid)?;
        if !seen.insert(model.id.clone())
            || raw
                .get("variants")
                .is_some_and(|v| v.as_array().is_none_or(|a| a.len() != model.variants.len()))
        {
            return Err(invalid());
        }
        if !model.enabled || model.status == "deprecated" {
            continue;
        }
        model.tools = false;
        project_model_for_tool(
            TOOL_OPENCODE,
            &NativeModelEntry {
                provider_id: Some(&model.provider_id),
                model_id: Some(&model.id),
                name: Some(&model.name),
                variants: Some(model.variants.clone()),
                tools: false,
            },
        )
        .ok_or_else(invalid)?;
        models.push(model);
    }
    Ok(models)
}

pub(super) fn available(options: &[ModelOption], selection: &ModelSelection) -> bool {
    options.iter().any(|m| {
        m.provider_id == selection.provider_id
            && m.id == selection.id
            && (m.variants.is_empty() && selection.variant == "default"
                || m.variants.contains(&selection.variant))
    })
}

fn valid_session_id(id: &str) -> bool {
    id.starts_with("ses")
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) fn binding(
    response: &Value,
    directory: &str,
    model: &ModelSelection,
    expected: Option<&str>,
) -> Result<SessionInfo, AdapterError> {
    let data = &response["data"];
    let info = parse_session_info(data)?;
    if !valid_session_id(&info.id)
        || expected.is_some_and(|id| id != info.id)
        || data["permissions"] != denied()
        || info.location_directory.as_deref() != Some(directory)
        || info.model.as_ref().is_none_or(|m| {
            m.provider_id != model.provider_id
                || m.id != model.id
                || m.variant.as_deref() != Some(model.variant.as_str())
        })
    {
        return Err(AdapterError::SessionBindingChanged("trial".into()));
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_native_session_on_get_loses_the_mapping() {
        let session = "/api/session/ses_1";
        assert!(matches!(
            http_error(404, session, true),
            AdapterError::SessionNotOwned(_)
        ));
        for (status, path, get) in [
            (404, "/api/model?location%5Bdirectory%5D=work", true),
            (404, "/api/session", false),
            (404, "/api/session/ses_1/prompt", false),
            (404, "/api/session/ses_1/message", true),
            (404, session, false),
            (500, session, true),
        ] {
            assert!(matches!(
                http_error(status, path, get),
                AdapterError::Protocol(_)
            ));
        }
    }

    #[test]
    fn only_the_explicit_live_litellm_model_and_denied_tools_may_be_bound() {
        let dir = r"C:\试用 工作";
        let selected = ModelSelection::new("litellm", "trial-model", "default");
        let data = json!({"data":[
            {"providerID":"other","id":"open","enabled":true},
            {"providerID":"litellm","id":"disabled","enabled":false},
            {"providerID":"litellm","id":"trial-model","enabled":true,"variants":[{"id":"default"}],"capabilities":{"tools":true}}
        ]});
        let options = catalog(&data).unwrap();
        assert_eq!(options.len(), 1);
        assert!(!options[0].tools);
        assert!(available(&options, &selected));
        for model in [
            ModelSelection::new("other", "open", "default"),
            ModelSelection::new("litellm", "disabled", "default"),
            ModelSelection::new("litellm", "trial-model", "other"),
        ] {
            assert!(!available(&options, &model));
        }
        let default_only = catalog(&json!({"data":[{
            "providerID":"litellm", "id":"trial-model", "enabled":true,
            "status":"active", "variants":[]
        }]}))
        .unwrap();
        assert!(available(&default_only, &selected));
        assert!(!available(
            &default_only,
            &ModelSelection::new("litellm", "trial-model", "other")
        ));
        let mut session = json!({"data":{"id":"ses_1","location":{"directory":dir},
            "model":{"providerID":"litellm","id":"trial-model","variant":"default"},
            "permissions":[{"action":"*","resource":"*","effect":"deny"}]}});
        assert!(binding(&session, dir, &selected, Some("ses_1")).is_ok());
        for (field, value) in [
            ("id", json!("ses_other")),
            ("location", json!({"directory":"C:\\other"})),
            (
                "model",
                json!({"providerID":"litellm","id":"other","variant":"default"}),
            ),
            ("model", json!({"providerID":"litellm","id":"trial-model"})),
            ("permissions", json!([])),
        ] {
            let original = session["data"][field].take();
            session["data"][field] = value;
            assert!(binding(&session, dir, &selected, Some("ses_1")).is_err());
            session["data"][field] = original;
        }
    }
}
