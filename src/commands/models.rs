//! The model picker behind the REPL's `/model`: the provider → model →
//! thinking cascade saved as the shared default. The `yak models` CLI is
//! gone — this is library code only.

use crate::core::config;

// interactive wizard — mode → provider → model → thinking depth

/// The qualified model selected before choosing its thinking effort.
pub struct ModelChoice {
    pub model: String,
}

/// The provider → model picker. Cancelling either step returns None.
pub fn cascade_model_picker(
    extensions: &crate::agent::ext::Extensions,
    current: &str,
) -> Option<ModelChoice> {
    let cfg = config::load();
    if cfg.providers.is_empty() {
        eprintln!(
            "{}no models available (configure a provider){}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
        return None;
    }
    let current_provider = current.split_once('/').map(|(p, _)| p);
    // step 1: the provider (skipped when only one is configured)
    let (pname, provider) = if cfg.providers.len() == 1 {
        let (pname, provider) = cfg.providers.iter().next().expect("len checked");
        (pname.clone(), provider)
    } else {
        let items: Vec<String> = cfg
            .providers
            .keys()
            .map(|name| {
                let marker = if current_provider == Some(name.as_str()) {
                    " ←"
                } else {
                    ""
                };
                // no configured-model count here: it reads as the provider's
                // catalog size and is wrong the moment the live list is
                // fetched (opencode-go showed "3 models", then listed 36);
                // the real count needs a network round trip
                format!("{name}{marker}")
            })
            .collect();
        let i = crate::term::lineedit::pick("provider:", &items, false)?;
        let (pname, provider) = cfg.providers.iter().nth(i).expect("picked in range");
        (pname.clone(), provider)
    };
    // Fetch the selected provider's current catalog. An installed provider
    // plugin owns discovery for its kinds; the core catalog remains for the
    // built-in wire families.
    let key = cfg.api_key(provider).unwrap_or_default();
    let key_opt = (!key.is_empty()).then_some(key.as_str());
    let result: Result<Vec<String>, String> =
        match extensions.provider_models(&pname, provider, key_opt) {
            Ok(Some(found)) => {
                if let Some(url) = found.url {
                    eprintln!(
                        "{}fetching models from {url} …{}",
                        crate::theme::err().dim,
                        crate::theme::err().reset
                    );
                } else {
                    eprintln!(
                        "{}fetching models from {pname} …{}",
                        crate::theme::err().dim,
                        crate::theme::err().reset
                    );
                }
                Ok(found.models.into_iter().map(|model| model.id).collect())
            }
            Ok(None) if crate::providers::is_builtin_provider_kind(&provider.kind) => {
                eprintln!(
                    "{}fetching models from {pname} …{}",
                    crate::theme::err().dim,
                    crate::theme::err().reset
                );
                crate::providers::catalog::fetch_models(&provider.kind, &provider.base_url, &key)
            }
            Ok(None) => Err(format!(
                "provider kind '{}' needs an installed provider plugin",
                provider.kind
            )),
            Err(e) => Err(e),
        };
    let ids = match result {
        Ok(ids) => ids,
        Err(e) => {
            eprintln!("could not list models from {pname}: {e}");
            return None;
        }
    };
    if ids.is_empty() {
        eprintln!("no models available for {pname}");
        return None;
    }
    let current_model = current.split_once('/').map(|(_, m)| m);
    let items: Vec<String> = ids
        .iter()
        .map(|mid| {
            let marker = if current_provider == Some(pname.as_str())
                && current_model == Some(mid.as_str())
            {
                " ←"
            } else {
                ""
            };
            format!("{mid}{marker}")
        })
        .collect();
    let i = crate::term::lineedit::pick("models:", &items, false)?;
    let mid = ids[i].clone();
    Some(ModelChoice {
        model: format!("{pname}/{mid}"),
    })
}

/// The interactive effort-level picker.
/// Returns Some(None) when "(model default)" was chosen, None on cancel.
pub fn thinking_picker(
    model: &crate::providers::ResolvedModel,
    current: Option<&str>,
) -> Option<Option<String>> {
    let levels = model.thinking_levels();
    if levels.is_empty() {
        eprintln!(
            "No documented thinking levels for {} (using model default)",
            model.qualified_id()
        );
    }
    let mut choices = vec![None];
    choices.extend(levels.into_iter().map(Some));
    // Put the active setting first so Enter alone keeps it.
    if let Some(index) = choices.iter().position(|level| level.as_deref() == current) {
        let active = choices.remove(index);
        choices.insert(0, active);
    }
    let items: Vec<String> = choices
        .iter()
        .map(|level| {
            let label = level.as_deref().unwrap_or("(model default)");
            format!(
                "{label}{}",
                if level.as_deref() == current {
                    " ←"
                } else {
                    ""
                }
            )
        })
        .collect();
    let index = crate::term::lineedit::pick("thinking:", &items, false)?;
    Some(choices[index].clone())
}
