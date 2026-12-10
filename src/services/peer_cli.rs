use crate::configs::{HubConfig, PeerConfig, ProfileConfig};
use crate::services::peer;
use std::collections::HashMap;

const USAGE: &str = "usage: llm-hub peer <add|list|remove|test>";

pub async fn run(args: &[String]) -> Result<(), String> {
    match args {
        [action, rest @ ..] if action == "add" => add(rest),
        [action] if action == "list" => list(),
        [action, name] if action == "remove" => remove(name),
        [action, name] if action == "test" => test(name).await,
        _ => Err(USAGE.to_owned()),
    }
}

fn add(args: &[String]) -> Result<(), String> {
    let [name, url, flags @ ..] = args else {
        return Err(
            "usage: llm-hub peer add <name> <url> [--key K] [--allow-lan] [--smart-auto]"
                .to_owned(),
        );
    };
    let (key, allow_lan, smart_auto) = parse_add_flags(flags)?;
    let normalized = PeerConfig::normalize_url(url, allow_lan)?;
    let vars = crate::load_env_vars();
    let config = HubConfig::from_map(&vars).map_err(|error| format!("config error: {error}"))?;
    if config
        .profile(name)
        .is_some_and(|profile| profile.peer.is_none())
    {
        return Err(format!("profile {name} already exists and is not a peer"));
    }
    let profile = ProfileConfig {
        name: name.clone(),
        display_name: Some(name.clone()),
        base_url: normalized,
        api_key: key,
        extra_headers: Vec::new(),
        timeout_ms: None,
        enabled: true,
        static_models: Vec::new(),
        pricing: crate::configs::TokenRates::default(),
        model_prices: HashMap::new(),
        managed: None,
        copilot: None,
        peer: Some(PeerConfig {
            enabled: true,
            allow_lan,
            smart_auto,
        }),
        keep_warm: false,
        exclude_models: Vec::new(),
        first_byte_timeout_ms: None,
        tuner: crate::configs::LocalTunerConfig::default(),
        local: None,
        budget_monthly_usd: None,
        quota_cooldown: None,
        bedrock_chat_cache: None,
        data_policy: crate::services::data_policy::DataPolicy::default(),
        provider: Some(name.clone()),
        known_quota_requests_per_day: None,
    };
    let mut names = config
        .profiles
        .iter()
        .map(|profile| profile.name.clone())
        .collect::<Vec<_>>();
    if !names.contains(name) {
        names.push(name.clone());
    }
    let runtime = crate::HubRuntime::process();
    let env_file = runtime.writable_env_file()?;
    crate::services::env_writer::upsert_profile(env_file, &profile, &names)?;
    println!("Added peer {name} at {}", profile.base_url);
    Ok(())
}

fn parse_add_flags(flags: &[String]) -> Result<(String, bool, bool), String> {
    let mut key = String::new();
    let mut allow_lan = false;
    let mut smart_auto = false;
    let mut index = 0;
    while index < flags.len() {
        match flags[index].as_str() {
            "--key" => {
                key = flags
                    .get(index + 1)
                    .cloned()
                    .ok_or("--key requires a value")?;
                index += 2;
            }
            "--allow-lan" => {
                allow_lan = true;
                index += 1;
            }
            "--smart-auto" => {
                smart_auto = true;
                index += 1;
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok((key, allow_lan, smart_auto))
}

fn list() -> Result<(), String> {
    let config = HubConfig::from_map(&crate::load_env_vars())
        .map_err(|error| format!("config error: {error}"))?;
    for profile in config
        .profiles
        .iter()
        .filter(|profile| profile.peer.is_some())
    {
        let peer = profile.peer.as_ref().ok_or("missing peer settings")?;
        println!(
            "{}\t{}\tsmart-auto={}\tkey={}",
            profile.name,
            profile.base_url,
            peer.smart_auto,
            masked(&profile.api_key)
        );
    }
    Ok(())
}

fn remove(name: &str) -> Result<(), String> {
    let config = HubConfig::from_map(&crate::load_env_vars())
        .map_err(|error| format!("config error: {error}"))?;
    let profile = config
        .profile(name)
        .ok_or_else(|| format!("no such peer: {name}"))?;
    if profile.peer.is_none() {
        return Err(format!("profile {name} is not a peer"));
    }
    let remaining = config
        .profiles
        .iter()
        .filter(|profile| profile.name != name)
        .map(|profile| profile.name.clone())
        .collect::<Vec<_>>();
    let runtime = crate::HubRuntime::process();
    crate::services::env_writer::remove_profile(runtime.writable_env_file()?, name, &remaining)?;
    println!("Removed peer {name}");
    Ok(())
}

async fn test(name: &str) -> Result<(), String> {
    let config = HubConfig::from_map(&crate::load_env_vars())
        .map_err(|error| format!("config error: {error}"))?;
    let profile = config
        .profile(name)
        .ok_or_else(|| format!("no such peer: {name}"))?;
    if profile.peer.is_none() {
        return Err(format!("profile {name} is not a peer"));
    }
    let client = crate::services::http_client::builder()
        .build()
        .map_err(|error| error.to_string())?;
    let snapshot = peer::probe(&client, profile).await;
    if snapshot.reachable {
        println!("{name}: reachable, {} models", snapshot.models.len());
        return Ok(());
    }
    Err(format!("{name}: {}", snapshot.message))
}

fn masked(key: &str) -> &str {
    if key.is_empty() { "none" } else { "set" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_flags_parse_without_exposing_the_key() {
        let args = vec![
            "--key".into(),
            "secret".into(),
            "--allow-lan".into(),
            "--smart-auto".into(),
        ];
        assert_eq!(
            parse_add_flags(&args).unwrap(),
            ("secret".into(), true, true)
        );
        assert_eq!(masked("secret"), "set");
    }
}
