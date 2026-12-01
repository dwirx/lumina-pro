#[derive(Clone)]
#[cfg_attr(windows, derive(serde::Deserialize))]
pub struct Model {
    pub name: String,
    pub digest: String,
    pub size: u64,
}

pub fn list() -> Result<Vec<Model>, String> {
    #[cfg(windows)]
    {
        #[derive(serde::Deserialize)]
        struct Tags {
            models: Option<Vec<Model>>,
        }
        let body = super::windows_http::Client::ollama_request(None).map_err(|error| {
            format!("Could not reach Ollama at 127.0.0.1:11434. Start Ollama and retry. {error}")
        })?;
        let mut models = serde_json::from_slice::<Tags>(&body)
            .map_err(|error| format!("Unexpected Ollama model list. {error}"))?
            .models
            .ok_or_else(|| "Ollama did not return a local model list.".to_owned())?;
        models.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name)));
        Ok(models)
    }
    #[cfg(not(windows))]
    Err("Ollama integration is available on Windows.".into())
}

pub fn remove(model: &Model) -> Result<Vec<Model>, String> {
    let mut models = list()?;
    if model.digest.is_empty()
        || !models
            .iter()
            .any(|current| current.name == model.name && current.digest == model.digest)
    {
        return Err(
            "This model changed since it was listed. Load the current model list and retry.".into(),
        );
    }
    #[cfg(windows)]
    {
        let request = serde_json::to_vec(&serde_json::json!({ "model": model.name }))
            .map_err(|e| e.to_string())?;
        super::windows_http::Client::ollama_request(Some(&request)).map_err(|error| {
            format!(
                "Ollama could not confirm removal. Reload the list to verify the outcome. {error}"
            )
        })?;
    }
    models.retain(|current| current.name != model.name);
    Ok(models)
}
