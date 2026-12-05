use std::sync::Arc;

use anyhow::Result;

use super::ModelEgressConfig;

const PORT: u16 = 18080;
const UPSTREAM: &str = "https://opencode.ai/inference/go/openai/v1";
const MODEL: &str = "deepseek-v4.1-flash";
const USER_AGENT: &str = concat!(
    "swing/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/crlfe/swing)"
);

pub fn model_config(api_key: Option<String>) -> ModelEgressConfig {
    ModelEgressConfig {
        port: PORT,
        upstream: Arc::from(UPSTREAM),
        model: Arc::from(MODEL),
        api_key: api_key.map(Arc::from),
        user_agent: Arc::from(USER_AGENT),
    }
}

pub fn upstream_path(path: &str) -> Option<&'static str> {
    (path == "/v1/chat/completions").then_some("/chat/completions")
}

pub fn rewrite_body(body: &[u8], model: &str) -> Result<Vec<u8>> {
    let mut json: serde_json::Value = serde_json::from_slice(body)?;
    if !json.is_object() {
        anyhow::bail!("request body must be a JSON object");
    }
    json["model"] = serde_json::Value::String(model.to_string());
    Ok(serde_json::to_vec(&json)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_forwards_chat_completions() {
        assert_eq!(
            upstream_path("/v1/chat/completions"),
            Some("/chat/completions")
        );
        assert_eq!(upstream_path("/v1/models"), None);
        assert_eq!(upstream_path("/v1/../usage"), None);
    }

    #[test]
    fn forces_the_configured_model() {
        let body = rewrite_body(br#"{"model":"other","messages":[]}"#, MODEL).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["model"], MODEL);
    }

    #[test]
    fn rejects_non_object_json() {
        assert!(rewrite_body(b"[]", MODEL).is_err());
        assert!(rewrite_body(br#""text""#, MODEL).is_err());
        assert!(rewrite_body(b"null", MODEL).is_err());
    }
}
