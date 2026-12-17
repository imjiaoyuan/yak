//! The provider lifecycle behind the REPL's `/login` and `/logout`: the
//! wizard (pick a provider, paste the key, pick the default model
//! — esc cancels at every step) and the removal picker. The
//! `yak login`/`yak logout` CLI is gone — this is library code only.

use std::io::{BufRead, Write};

use crate::core::config::{self, Provider};

/// Remove a provider from config and clear any default that pointed at it,
/// reporting the outcome to stderr. One save covers the provider removal;
/// the default clear is a separate read-modify-write so a failure there
/// warns without rolling back the removal.
fn remove_provider(
    cfg: &mut config::Config,
    name: &str,
    provider: Provider,
    extensions: &crate::agent::ext::Extensions,
) -> Result<(), String> {
    config::save(cfg).map_err(|e| e.to_string())?;
    // a provider plugin owns its credentials (for example auth.json); ask it
    // to drop them.
    let auth_file = crate::core::config::user_dir().join("auth.json");
    if let Err(e) = extensions.provider_logout(name, &provider) {
        eprintln!(
            "{}Warning: could not remove the saved login from {}: {e}{}",
            crate::theme::err().dim,
            auth_file.display(),
            crate::theme::err().reset
        );
    }
    eprintln!(
        "{}removed provider '{name}' (and its key) from {}{}",
        crate::theme::err().dim,
        config::config_path().display(),
        crate::theme::err().reset
    );
    match config::clear_default_for(name) {
        Ok(true) => eprintln!(
            "{}cleared the default model (pointed at {name}){}",
            crate::theme::err().dim,
            crate::theme::err().reset
        ),
        Ok(false) => {}
        Err(e) => eprintln!(
            "{}Warning: could not clear the default model pointed at {name}: {e}{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        ),
    }
    Ok(())
}

struct Preset {
    name: String,
    kind: String,
    base_url: String,
    env: String,
    /// interactive URL building: cloudflare-gateway | cloudflare-workers | azure
    template: Option<&'static str>,
}

/// The preset catalog: every catalogued provider plus plugin-contributed
/// presets and the interactive URL-template providers (Cloudflare gateways,
/// Azure). Alphabetical — the picker is a menu, not a registry dump.
fn presets(extensions: &crate::agent::ext::Extensions) -> Result<Vec<Preset>, String> {
    let mut by_name: std::collections::BTreeMap<String, Preset> = std::collections::BTreeMap::new();
    for entry in crate::providers::catalog::all() {
        by_name.insert(
            entry.id.to_string(),
            Preset {
                name: entry.id.to_string(),
                kind: entry.kind.to_string(),
                base_url: entry.base_url.to_string(),
                env: entry.env.to_string(),
                template: None,
            },
        );
    }
    for preset in extensions.provider_presets()? {
        if by_name.contains_key(&preset.id) {
            return Err(format!(
                "provider plugin preset '{}' clashes with an existing preset",
                preset.id
            ));
        }
        by_name.insert(
            preset.id.clone(),
            Preset {
                name: preset.id,
                kind: preset.kind,
                base_url: preset.base_url,
                env: preset.env,
                template: None,
            },
        );
    }
    for (name, kind, template) in [
        (
            "cloudflare-ai-gateway",
            "openai-compat",
            "cloudflare-gateway",
        ),
        (
            "cloudflare-workers-ai",
            "openai-compat",
            "cloudflare-workers",
        ),
        ("azure-openai", "openai-compat", "azure"),
    ] {
        by_name.insert(
            name.to_string(),
            Preset {
                name: name.to_string(),
                kind: kind.to_string(),
                base_url: String::new(),
                env: String::new(),
                template: Some(template),
            },
        );
    }
    Ok(by_name.into_values().collect())
}

/// Menu over the configured providers; removing one drops its config.json
/// entry, key included.
pub(crate) fn logout_picker(extensions: &crate::agent::ext::Extensions) -> Result<(), String> {
    let mut cfg = config::load();
    if cfg.providers.is_empty() {
        eprintln!(
            "{}no providers configured (yak login){}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
        return Ok(());
    }
    let items: Vec<String> = cfg
        .providers
        .iter()
        .map(|(n, p)| format!("{:<11} {} ({} models)", n, p.base_url, p.models.len()))
        .collect();
    let Some(i) = crate::term::lineedit::pick("remove provider:", &items, true) else {
        eprintln!(
            "{}aborted{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
        return Ok(());
    };
    let name = cfg
        .providers
        .keys()
        .nth(i)
        .expect("picked in range")
        .clone();
    let provider = cfg.providers.remove(&name).expect("picked in range");
    remove_provider(&mut cfg, &name, provider, extensions)
}

/// The name to prefill for a catalog preset: `base` when free, else the
/// first free `base-2`, `base-3`, … — the second subscription to one
/// provider needs its own name, and `taken` is the configured provider set.
fn next_free_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_string();
    }
    (2..10_000)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| base.to_string())
}

fn prompt(label: &str) -> Option<String> {
    eprint!("{label}: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line).ok()?;
    if n == 0 {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "\u{1b}" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `prompt` with a shown default: enter (empty answer) takes it, esc/EOF
/// cancels.
fn prompt_with_default(label: &str, default: &str) -> Option<String> {
    eprint!("{label} (default {default}): ");
    std::io::stderr().flush().ok()?;
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).ok()? == 0 {
        return None;
    }
    default_answer(&line, default)
}

fn default_answer(line: &str, default: &str) -> Option<String> {
    match line.trim() {
        "" => Some(default.to_string()),
        "\u{1b}" => None,
        value => Some(value.to_string()),
    }
}

pub(crate) fn wizard(
    extensions: &crate::agent::ext::Extensions,
    preset_arg: Option<&str>,
) -> Result<(), String> {
    let plugin_kinds = extensions.provider_kinds()?;
    // step 1 — provider. Alphabetical, plus `custom` for a base URL we do
    // not know. esc here (or at any later step) aborts the whole thing: no
    // partial config is written. A provider named on the command line
    // (`/login openai`) answers this step up front.
    let list = presets(extensions)?;
    let fast = preset_arg.is_some_and(|name| name != "custom");
    let picked: Option<usize> = match preset_arg {
        // `custom` has no catalog values to prefill: it still asks
        Some("custom") => None,
        Some(wanted) => Some(
            list.iter()
                .position(|p| p.name == wanted)
                .ok_or_else(|| format!("unknown provider '{wanted}' — run /login to pick one"))?,
        ),
        None => {
            let mut items: Vec<String> = list
                .iter()
                .map(|p| {
                    let base = if p.base_url.is_empty() {
                        "(URL prompted)".to_string()
                    } else {
                        p.base_url.clone()
                    };
                    format!("{:<26} {}", p.name, base)
                })
                .collect();
            items.push("custom".to_string());
            let Some(idx) = crate::term::lineedit::pick("Add a provider:", &items, true) else {
                eprintln!(
                    "{}aborted{}",
                    crate::theme::err().dim,
                    crate::theme::err().reset
                );
                return Ok(());
            };
            (idx < list.len()).then_some(idx)
        }
    };
    let preset: Option<&Preset> = picked.map(|i| &list[i]);
    // a second subscription to the same provider (two OpenCode Go keys) is a
    // second provider entry: prefill the next free name so the new one never
    // silently overwrites the first
    let preset_name = match preset {
        Some(p) => {
            let cfg = config::load();
            next_free_name(&p.name, |n| cfg.providers.contains_key(n))
        }
        None => String::new(),
    };

    // name and URL are decided before the key so esc during the key step
    // still has nothing to undo — nothing is written until the key is in.
    // The fast path takes the catalog entry as typed instead of asking for
    // values it already knows.
    let name = match &preset {
        Some(_) if fast => preset_name.clone(),
        Some(_) => prompt_with_default("Provider name", &preset_name).ok_or("cancelled")?,
        None => prompt("Provider name (e.g. my-proxy)").ok_or("cancelled")?,
    };
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("invalid provider name: {name}"));
    }
    let kind = match &preset {
        Some(p) => p.kind.clone(),
        None => {
            let mut kinds: Vec<String> = ["openai-compat", "anthropic", "responses"]
                .into_iter()
                .map(str::to_string)
                .collect();
            for (kind, _) in &plugin_kinds {
                if !kinds.contains(kind) {
                    kinds.push(kind.clone());
                }
            }
            loop {
                let label = format!("Kind [{}]", kinds.join("/"));
                let Some(k) = prompt_with_default(&label, "openai-compat") else {
                    return cancelled();
                };
                if kinds.contains(&k) {
                    break k;
                }
                eprintln!("kind must be {}", kinds.join(", "));
            }
        }
    };
    let base_url = match preset.and_then(|p| p.template) {
        Some("cloudflare-gateway") => {
            let Some(acct) = prompt("Cloudflare account id") else {
                return cancelled();
            };
            let Some(gw) = prompt("Gateway id") else {
                return cancelled();
            };
            format!("https://gateway.ai.cloudflare.com/v1/{acct}/{gw}")
        }
        Some("cloudflare-workers") => {
            let Some(acct) = prompt("Cloudflare account id") else {
                return cancelled();
            };
            format!("https://api.cloudflare.com/client/v4/accounts/{acct}/ai/v1")
        }
        Some("azure") => {
            let Some(res) = prompt("Azure resource name") else {
                return cancelled();
            };
            format!("https://{res}.openai.azure.com/openai/v1")
        }
        _ => match &preset {
            Some(p) if fast => p.base_url.clone(),
            Some(p) => prompt_with_default("Base URL", &p.base_url).ok_or("cancelled")?,
            None => prompt("Base URL (e.g. https://api.deepseek.com/v1)").ok_or("cancelled")?,
        },
    };
    // refuse a URL that cannot be requested here, at the prompt the user is
    // looking at: otherwise the failure surfaces later as an opaque "invalid
    // uri character" from the model fetch, and the wizard would happily write
    // the broken base URL to config once a model id was typed
    validate_base_url(&base_url)?;
    if fast {
        eprintln!(
            "{}provider {name} · {kind} · {base_url}{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
    }

    // step 2 — a provider plugin can declare OAuth authentication; a kind
    // outside the three core wire families requires its plugin.
    let plugin_meta = extensions.provider_meta(&kind)?;
    if !crate::providers::is_builtin_provider_kind(&kind) && plugin_meta.is_none() {
        return Err(format!(
            "provider kind '{kind}' needs an installed provider plugin (copy extensions/providers into ~/.yak/extensions/)"
        ));
    }
    if plugin_meta
        .as_ref()
        .is_some_and(|meta| meta.auth == crate::agent::ext::ProviderAuth::OAuth)
    {
        return provider_plugin_login(extensions, &name, &kind, &base_url);
    }

    // step 2 — the key, hidden. Empty answer takes the detected env var as a
    // ${VAR} reference. esc aborts without writing anything.
    let detected = preset
        .and_then(|p| {
            if !p.env.is_empty() {
                Some(p.env.as_str())
            } else {
                env_for(&p.name)
            }
        })
        .filter(|k| std::env::var_os(k).is_some())
        .or_else(|| {
            // custom flow: check the obvious names for the chosen kind
            let vars: &[&str] = if kind == "anthropic" {
                &["ANTHROPIC_API_KEY"]
            } else {
                &["OPENAI_COMPAT_API_KEY", "OPENAI_API_KEY"]
            };
            vars.iter().find(|k| std::env::var_os(k).is_some()).copied()
        });
    let hint = match detected {
        Some(var) => format!("API key (empty = use ${{{var}}}, esc cancels): "),
        None => "API key (esc cancels): ".to_string(),
    };
    let typed = match crate::term::read_hidden(&hint) {
        Ok(value) => value.trim().to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return cancelled(),
        Err(e) => return Err(format!("cannot read API key: {e}")),
    };
    if typed.is_empty() && detected.is_none() {
        return Err("no API key entered".into());
    }
    let api_key: Option<String> = if typed.is_empty() {
        Some(format!("${{{}}}", detected.expect("checked above")))
    } else {
        Some(typed)
    };
    let fetch_key = match api_key.as_deref() {
        Some(k) if k.starts_with("${") && k.ends_with('}') => {
            std::env::var(&k[2..k.len() - 1]).unwrap_or_default()
        }
        Some(k) => k.to_string(),
        None => String::new(),
    };

    // step 3 — the default model, fetched live. Nothing has been written
    // yet; the single save below lands provider + default together.
    let provider = Provider {
        kind,
        base_url,
        api_key,
        models: Vec::new(),
        ..Default::default()
    };
    let models = fetch_models(extensions, &name, &provider, &fetch_key);
    let default = if models.is_empty() {
        let Some(m) = prompt("Model id (the default; e.g. deepseek-chat)") else {
            return cancelled();
        };
        Some(m)
    } else {
        let items: Vec<String> = models.clone();
        crate::term::lineedit::pick("default model:", &items, true).map(|i| models[i].clone())
    };
    let Some(default_model_id) = default else {
        return cancelled();
    };

    let mut cfg = config::load();
    cfg.providers.insert(name.clone(), provider);
    config::save(&cfg).map_err(|e| e.to_string())?;
    match config::try_set_default_model(&format!("{name}/{default_model_id}")) {
        Ok(()) => {}
        Err(e) => eprintln!("Warning: failed to save the default model: {e}"),
    }
    eprintln!(
        "{}default model: {name}/{default_model_id}{}",
        crate::theme::err().dim,
        crate::theme::err().reset
    );
    println!(
        "Provider '{name}' written to {}",
        config::config_path().display()
    );
    eprintln!("\nTry it:  yak -m {name} \"hello\"   |   yak  (bare = interactive session)");
    Ok(())
}

/// A base URL the `/models` request can be built from: an http(s) scheme and
/// no whitespace (ureq rejects a space with "http: invalid uri character").
fn validate_base_url(base_url: &str) -> Result<(), String> {
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err(format!(
            "invalid base URL (must start with http:// or https://): {base_url}"
        ));
    }
    if base_url.contains(char::is_whitespace) {
        return Err(format!(
            "invalid base URL (contains whitespace): {base_url}"
        ));
    }
    Ok(())
}

fn cancelled() -> Result<(), String> {
    eprintln!(
        "{}aborted — nothing written{}",
        crate::theme::err().dim,
        crate::theme::err().reset
    );
    Ok(())
}

/// Plugin-owned interactive login (OAuth/device/browser flow): the plugin
/// starts its callback listener and builds the URL, the host opens the
/// browser and multiplexes raw-terminal paste input with plugin polling.
fn provider_plugin_login(
    extensions: &crate::agent::ext::Extensions,
    name: &str,
    kind: &str,
    base_url: &str,
) -> Result<(), String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Err("provider login needs a terminal (the browser callback flow)".into());
    }
    let provider = Provider {
        kind: kind.to_string(),
        base_url: base_url.to_string(),
        ..Default::default()
    };
    let login = extensions
        .provider_login_start(name, &provider, None)?
        .ok_or_else(|| format!("no provider plugin handles kind '{kind}'"))?;
    eprintln!(
        "{}opening the browser to sign in …{}",
        crate::theme::err().dim,
        crate::theme::err().reset
    );
    eprintln!(
        "{}(no browser? open this URL manually:) {}{}",
        crate::theme::err().dim,
        login.url(),
        crate::theme::err().reset
    );
    crate::platform::open_url(login.url());
    if let Some(redirect) = login.redirect_uri() {
        eprintln!(
            "{}waiting for the login callback on {redirect}{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
    } else {
        eprintln!(
            "{}waiting for the login callback …{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
    }
    if wait_for_plugin_login(&login)?.is_none() {
        return cancelled();
    }
    let mut cfg = config::load();
    cfg.providers.insert(name.to_string(), provider.clone());
    config::save(&cfg).map_err(|e| e.to_string())?;
    let models: Vec<String> = match extensions.provider_models(name, &provider, None) {
        Ok(Some(found)) => {
            if let Some(url) = found.url {
                eprintln!("Fetching models from {url} ...");
            }
            found.models.into_iter().map(|model| model.id).collect()
        }
        Ok(None) => {
            return Err(format!(
                "login saved, but no provider plugin handles kind '{kind}' — retry /model"
            ));
        }
        Err(e) => {
            return Err(format!(
                "login saved, but could not discover models: {e} — retry /model"
            ));
        }
    };
    let first = models
        .first()
        .ok_or("login saved, but no visible models returned — retry /model")?;
    config::try_set_default_model(&format!("{name}/{first}"))
        .map_err(|e| format!("provider saved but the default model was not: {e}"))?;
    eprintln!(
        "{}default model: {name}/{}{}",
        crate::theme::err().dim,
        first,
        crate::theme::err().reset
    );
    let auth_file = login
        .auth_file()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::core::config::user_dir().join("auth.json"));
    println!("Login for '{name}' saved to {}", auth_file.display());
    Ok(())
}

/// Wait for whichever finishes first: the plugin's browser callback or a
/// redirect URL pasted into the raw terminal. Returns None when esc/ctrl-c/
/// an empty enter cancels; cancellation also tells the plugin to close its
/// listener and drop login state.
fn wait_for_plugin_login(login: &crate::agent::ext::ProviderLogin) -> Result<Option<()>, String> {
    let p = crate::theme::err();
    let prompt = format!(
        "{}Redirect URL (or just wait for the browser — esc cancels): {}",
        p.dim, p.reset
    );
    let deadline = std::time::Instant::now() + LOGIN_TIMEOUT;
    let Some(mut term) = crate::platform::RawTerm::acquire(1, 0) else {
        eprintln!("{prompt}");
        eprintln!(
            "{}(keyboard input unavailable — waiting for the browser){}",
            p.dim, p.reset
        );
        loop {
            match login.poll() {
                Ok(true) => return Ok(Some(())),
                Ok(false) => {}
                Err(e) => {
                    login.cancel();
                    return Err(e);
                }
            }
            if crate::core::http::interrupted() {
                crate::core::http::clear_interrupt();
                login.cancel();
                return Ok(None);
            }
            if std::time::Instant::now() >= deadline {
                login.cancel();
                return Err("login timed out (10 min) — run /login again".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let mut out = std::io::stderr();
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let mut buffer = String::new();
    loop {
        match login.poll() {
            Ok(true) => {
                let _ = writeln!(out);
                return Ok(Some(()));
            }
            Ok(false) => {}
            Err(e) => {
                let _ = writeln!(out);
                login.cancel();
                return Err(e);
            }
        }
        if crate::core::http::interrupted() {
            crate::core::http::clear_interrupt();
            let _ = writeln!(out);
            login.cancel();
            return Ok(None);
        }
        match term.next_byte() {
            crate::platform::RawByte::Key(0x03 | 0x04) => {
                let _ = writeln!(out);
                login.cancel();
                return Ok(None);
            }
            crate::platform::RawByte::Key(0x1b) => match term.next_byte() {
                crate::platform::RawByte::Timeout => {
                    let _ = writeln!(out);
                    login.cancel();
                    return Ok(None);
                }
                crate::platform::RawByte::Key(b'[' | b'O') => loop {
                    match term.next_byte() {
                        crate::platform::RawByte::Key(b) if (0x40..=0x7e).contains(&b) => break,
                        crate::platform::RawByte::Key(_) => {}
                        crate::platform::RawByte::Timeout => break,
                    }
                },
                crate::platform::RawByte::Key(_) => {}
            },
            crate::platform::RawByte::Key(b'\r' | b'\n') => {
                let _ = writeln!(out);
                let value = buffer.trim().to_string();
                if value.is_empty() {
                    login.cancel();
                    return Ok(None);
                }
                match login.callback(&value) {
                    Ok(true) => return Ok(Some(())),
                    Ok(false) => {
                        login.cancel();
                        return Err("login callback did not complete the sign-in".into());
                    }
                    Err(e) => {
                        login.cancel();
                        return Err(e);
                    }
                }
            }
            crate::platform::RawByte::Key(0x7f | 0x08) => {
                if buffer.pop().is_some() {
                    let _ = write!(out, "{}", crate::theme::cursor().erase_char);
                    let _ = out.flush();
                }
            }
            crate::platform::RawByte::Key(b) if b.is_ascii_graphic() || b == b' ' => {
                buffer.push(b as char);
                let _ = out.write_all(&[b]);
                let _ = out.flush();
            }
            crate::platform::RawByte::Key(_) => {}
            crate::platform::RawByte::Timeout => {
                if std::time::Instant::now() >= deadline {
                    let _ = writeln!(out);
                    login.cancel();
                    return Err("login timed out (10 min) — run /login again".into());
                }
            }
        }
    }
}

/// How long one login may sit waiting for the browser.
const LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// The catalog entry's env var, matching the registry (AZURE_OPENAI_API_KEY
/// for the azure preset, CLOUDFLARE_API_KEY for both cloudflare ones).
fn env_for(preset_name: &str) -> Option<&'static str> {
    match preset_name {
        "azure-openai" => Some("AZURE_OPENAI_API_KEY"),
        "cloudflare-ai-gateway" | "cloudflare-workers-ai" => Some("CLOUDFLARE_API_KEY"),
        _ => None,
    }
}

fn fetch_models(
    extensions: &crate::agent::ext::Extensions,
    name: &str,
    provider: &Provider,
    api_key: &str,
) -> Vec<String> {
    let key = (!api_key.is_empty()).then_some(api_key);
    let mut models = match extensions.provider_models(name, provider, key) {
        Ok(Some(found)) => {
            match found.url {
                Some(url) => eprintln!("Fetching models from {url} ..."),
                None => eprintln!("Fetching models from {name} ..."),
            }
            found.models.into_iter().map(|model| model.id).collect()
        }
        Ok(None) if crate::providers::is_builtin_provider_kind(&provider.kind) => {
            let (url, _) = crate::providers::catalog::fetch_models_url(
                &provider.kind,
                &provider.base_url,
                api_key,
            );
            eprintln!("Fetching models from {url} ...");
            crate::providers::catalog::fetch_models(&provider.kind, &provider.base_url, api_key)
                .unwrap_or_else(|e| {
                    eprintln!("could not fetch models ({e}) — falling back to the built-in list");
                    Vec::new()
                })
        }
        Ok(None) => {
            eprintln!(
                "provider kind '{}' needs an installed provider plugin — no models fetched",
                provider.kind
            );
            Vec::new()
        }
        Err(e) => {
            eprintln!("could not fetch models ({e}) — falling back to the built-in list");
            Vec::new()
        }
    };
    if models.is_empty() {
        eprintln!("the provider listed no models — falling back to the built-in list");
    }
    // the wizard's list is alphabetical regardless of the endpoint's order
    models.sort();
    models.dedup();
    models
}

#[cfg(test)]
mod tests {
    use super::{default_answer, next_free_name, validate_base_url};
    use std::collections::BTreeSet;

    #[test]
    fn an_unknown_provider_name_is_refused_before_any_prompt() {
        // `/login nope` fails loudly instead of falling back to the menu
        let host = crate::agent::ext::Extensions::empty();
        let err = super::wizard(&host, Some("nope")).unwrap_err();
        assert!(err.contains("unknown provider 'nope'"), "{err}");
        assert!(err.contains("/login"), "the error names the menu: {err}");
    }

    #[test]
    fn base_url_validation_refuses_whitespace_and_missing_schemes() {
        // the regression: the catalog shipped ".../aterminal coding/paas/v4"
        // and the wizard accepted it, failing later as "invalid uri character"
        assert_eq!(
            validate_base_url("https://api.z.ai/aterminal coding/paas/v4").unwrap_err(),
            "invalid base URL (contains whitespace): https://api.z.ai/aterminal coding/paas/v4"
        );
        assert!(validate_base_url("api.deepseek.com/v1").is_err());
        assert!(validate_base_url("ftp://example.com").is_err());
        assert!(validate_base_url("https://api.z.ai/api/coding/paas/v4").is_ok());
        assert!(validate_base_url("http://localhost:11434/v1").is_ok());
    }

    #[test]
    fn a_default_prompt_distinguishes_enter_from_escape() {
        assert_eq!(default_answer("\n", "preset"), Some("preset".into()));
        assert_eq!(default_answer("\u{1b}\n", "preset"), None);
        assert_eq!(default_answer("custom\n", "preset"), Some("custom".into()));
    }

    fn taken(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_second_subscription_gets_the_next_free_name() {
        let set = taken(&["opencode-go"]);
        assert_eq!(
            next_free_name("opencode-go", |n| set.contains(n)),
            "opencode-go-2"
        );

        // the suffix walks past every name already in use
        let set = taken(&["opencode-go", "opencode-go-2", "opencode-go-3"]);
        assert_eq!(
            next_free_name("opencode-go", |n| set.contains(n)),
            "opencode-go-4"
        );

        // a free name is left as the caller typed it
        let empty = taken(&[]);
        assert_eq!(
            next_free_name("deepseek", |n| empty.contains(n)),
            "deepseek"
        );
    }
}
