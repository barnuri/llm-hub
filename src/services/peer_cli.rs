use crate::configs::{HubConfig, PeerConfig, ProfileConfig};
use crate::services::peer;
use std::collections::HashMap;

const USAGE: &str = "usage: llm-hub peer <add|list|remove|test>";

/// A peer is written to the hub that serves requests. Run from a folder with no .env, use the installed
/// service's folder, so the running hub reloads the change instead of a stray .env in the current folder.
fn use_service_dir() {
    if std::path::Path::new(crate::consts::ENV_FILE).exists() {
        return;
    }
    if let Some(dir) = crate::services::service_manager::installed_dir()
        && dir.join(crate::consts::ENV_FILE).exists()
    {
        let _ = std::env::set_current_dir(dir);
    }
}

pub async fn run(args: &[String]) -> Result<(), String> {
    use_service_dir();
    match args {
        [action, rest @ ..] if action == "add" => add(rest),
        [action] if action == "list" => list(),
        [action, name] if action == "remove" => remove(name),
        [action, name] if action == "test" => test(name).await,
        _ => Err(USAGE.to_owned()),
    }
}

fn add(args: &[String]) -> Result<(), String> {
    let vars = crate::load_env_vars();
    let config = HubConfig::from_map(&vars).map_err(|error| format!("config error: {error}"))?;
    let runtime = crate::HubRuntime::process();
    add_to_config(args, &config, runtime.writable_env_file()?)
}

fn add_to_config(
    args: &[String],
    config: &HubConfig,
    env_file: &std::path::Path,
) -> Result<(), String> {
    let [name, url, flags @ ..] = args else {
        return Err(
            "usage: llm-hub peer add <name> <url> [--key K] [--allow-lan] [--smart-auto]"
                .to_owned(),
        );
    };
    let (key, allow_lan, smart_auto) = parse_add_flags(flags)?;
    let normalized = PeerConfig::normalize_url(url, allow_lan)?;
    if config
        .profile(name)
        .is_some_and(|profile| profile.peer.is_none())
    {
        return Err(format!("profile {name} already exists and is not a peer"));
    }
    let profile = peer_profile(name, &normalized, key, allow_lan, smart_auto);
    let mut names = config
        .profiles
        .iter()
        .map(|profile| profile.name.clone())
        .collect::<Vec<_>>();
    if !names.contains(name) {
        names.push(name.clone());
    }
    crate::services::env_writer::upsert_profile(env_file, &profile, &names)?;
    println!("Added peer {name} at {}", profile.base_url);
    if let Some(warning) = no_key_warning(name, &profile.api_key) {
        eprintln!("{warning}");
    }
    Ok(())
}

/// The warning for a peer added without `--key`: the peer then accepts any caller that reaches its URL.
fn no_key_warning(name: &str, key: &str) -> Option<String> {
    key.is_empty().then(|| {
        format!(
            "warning: peer {name} has no key. Anyone who can reach it may use your models. Re-add it with --key K."
        )
    })
}

fn peer_profile(
    name: &str,
    base_url: &str,
    api_key: String,
    allow_lan: bool,
    smart_auto: bool,
) -> ProfileConfig {
    ProfileConfig {
        name: name.into(),
        display_name: Some(name.into()),
        base_url: PeerConfig::api_base_url(base_url),
        api_key,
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
        provider: Some(name.into()),
        known_quota_requests_per_day: None,
        extra_api_keys: Vec::new(),
    }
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
    for line in peer_lines(&config)? {
        println!("{line}");
    }
    Ok(())
}

fn peer_lines(config: &HubConfig) -> Result<Vec<String>, String> {
    config
        .profiles
        .iter()
        .filter(|profile| profile.peer.is_some())
        .map(|profile| {
            let peer = profile.peer.as_ref().ok_or("missing peer settings")?;
            Ok(format!(
                "{}\t{}\tsmart-auto={}\tkey={}",
                profile.name,
                profile.base_url,
                peer.smart_auto,
                masked(&profile.api_key)
            ))
        })
        .collect()
}

fn remove(name: &str) -> Result<(), String> {
    let config = HubConfig::from_map(&crate::load_env_vars())
        .map_err(|error| format!("config error: {error}"))?;
    let runtime = crate::HubRuntime::process();
    remove_from_config(&config, name, runtime.writable_env_file()?)
}

fn remove_from_config(
    config: &HubConfig,
    name: &str,
    env_file: &std::path::Path,
) -> Result<(), String> {
    peer_from_config(config, name)?;
    let remaining = config
        .profiles
        .iter()
        .filter(|profile| profile.name != name)
        .map(|profile| profile.name.clone())
        .collect::<Vec<_>>();
    crate::services::env_writer::remove_profile(env_file, name, &remaining)?;
    println!("Removed peer {name}");
    Ok(())
}

async fn test(name: &str) -> Result<(), String> {
    let config = HubConfig::from_map(&crate::load_env_vars())
        .map_err(|error| format!("config error: {error}"))?;
    let profile = peer_from_config(&config, name)?;
    let client = crate::services::http_client::builder()
        .build()
        .map_err(|error| error.to_string())?;
    let snapshot = peer::probe(&client, profile).await;
    test_result(name, &snapshot)
}

fn test_result(name: &str, snapshot: &peer::PeerSnapshot) -> Result<(), String> {
    if snapshot.reachable {
        let smoke = snapshot
            .smoke_message
            .as_deref()
            .unwrap_or("smoke SKIP: peer has no models");
        println!(
            "{name}: reachable, {} models, {smoke}",
            snapshot.models.len()
        );
        Ok(())
    } else {
        Err(format!("{name}: {}", snapshot.message))
    }
}

fn peer_from_config<'a>(config: &'a HubConfig, name: &str) -> Result<&'a ProfileConfig, String> {
    let profile = config
        .profile(name)
        .ok_or_else(|| format!("no such peer: {name}"))?;
    if profile.peer.is_none() {
        return Err(format!("profile {name} is not a peer"));
    }
    Ok(profile)
}

fn masked(key: &str) -> &str {
    if key.is_empty() { "none" } else { "set" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_dispatch_rejects_invalid_shapes_and_actions() {
        let cases = [
            vec![],
            vec!["unknown".into()],
            vec!["add".into()],
            vec!["remove".into()],
            vec!["test".into(), "a".into(), "b".into()],
        ];
        for args in cases {
            assert!(run(&args).await.unwrap_err().starts_with("usage:"));
        }
    }

    #[test]
    fn add_flags_reject_incomplete_and_unknown_options() {
        assert_eq!(
            parse_add_flags(&["--key".into()]).unwrap_err(),
            "--key requires a value"
        );
        assert_eq!(
            parse_add_flags(&["--wat".into()]).unwrap_err(),
            "unknown option --wat"
        );
        assert_eq!(parse_add_flags(&[]).unwrap(), (String::new(), false, false));
        assert_eq!(masked(""), "none");
    }

    #[test]
    fn no_key_warning_names_the_peer_only_when_the_key_is_empty() {
        let warning = no_key_warning("remote", "").unwrap();
        assert!(warning.contains("peer remote has no key"));
        assert!(warning.contains("--key"));
        assert_eq!(no_key_warning("remote", "secret"), None);
    }

    #[test]
    fn add_and_remove_persist_peer_settings() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        let config = HubConfig::from_map(&HashMap::new()).unwrap();
        let args = vec![
            "remote".into(),
            "https://peer.example".into(),
            "--key".into(),
            "secret".into(),
            "--smart-auto".into(),
        ];
        add_to_config(&args, &config, &env_file).unwrap();
        let saved = std::fs::read_to_string(&env_file).unwrap();
        assert!(saved.contains("PROFILES=remote"));
        assert!(saved.contains("REMOTE_BASE_URL=https://peer.example"));
        assert!(saved.contains("REMOTE_PEER=true"));
        assert!(saved.contains("REMOTE_PEER_SMART_AUTO=true"));

        let vars = dotenvy::from_path_iter(&env_file)
            .unwrap()
            .collect::<Result<HashMap<_, _>, _>>()
            .unwrap();
        let config = HubConfig::from_map(&vars).unwrap();
        remove_from_config(&config, "remote", &env_file).unwrap();
        let saved = std::fs::read_to_string(&env_file).unwrap();
        assert!(saved.contains("PROFILES="));
        assert!(!saved.contains("REMOTE_BASE_URL"));
    }

    #[test]
    fn add_rejects_an_existing_non_peer_and_remove_requires_a_peer() {
        let mut normal = peer_profile("local", "http://localhost", String::new(), false, false);
        normal.peer = None;
        let config = HubConfig {
            profiles: vec![normal],
            ..HubConfig::from_map(&HashMap::new()).unwrap()
        };
        let env_file = tempfile::NamedTempFile::new().unwrap();
        let error = add_to_config(
            &["local".into(), "http://localhost:8080".into()],
            &config,
            env_file.path(),
        )
        .unwrap_err();
        assert!(error.contains("already exists and is not a peer"));
        assert!(remove_from_config(&config, "local", env_file.path()).is_err());
    }

    #[test]
    fn test_result_reports_reachable_and_failed_peers() {
        let reachable = peer::PeerSnapshot {
            reachable: true,
            model_count: 2,
            models: vec!["a".into(), "b".into()],
            ..peer::PeerSnapshot::default()
        };
        assert!(test_result("remote", &reachable).is_ok());
        let mut no_models = reachable;
        no_models.models.clear();
        no_models.model_count = 0;
        no_models.smoke_status = None;
        no_models.smoke_message = Some("smoke SKIP: peer has no models".into());
        assert!(test_result("remote", &no_models).is_ok());
        assert_eq!(
            test_result("remote", &peer::PeerSnapshot::failed("offline")).unwrap_err(),
            "remote: offline"
        );
    }

    #[test]
    fn add_rejects_bad_arity_and_urls() {
        assert!(add(&["name".into()]).is_err());
        assert!(add(&["peer".into(), "ftp://peer.example".into()]).is_err());
    }

    #[test]
    fn peer_profile_carries_all_operator_settings() {
        let profile = peer_profile(
            "remote",
            "https://peer.example",
            "secret".into(),
            true,
            true,
        );
        assert_eq!(profile.name, "remote");
        assert_eq!(profile.display_name.as_deref(), Some("remote"));
        assert_eq!(profile.base_url, "https://peer.example/v1");
        assert_eq!(profile.api_key, "secret");
        assert_eq!(profile.provider.as_deref(), Some("remote"));
        assert_eq!(
            profile.peer,
            Some(PeerConfig {
                enabled: true,
                allow_lan: true,
                smart_auto: true,
            })
        );
    }

    #[test]
    fn peer_lookup_distinguishes_missing_and_non_peer_profiles() {
        let peer = peer_profile(
            "remote",
            "https://peer.example",
            String::new(),
            false,
            false,
        );
        let mut normal = peer_profile("local", "http://localhost", String::new(), false, false);
        normal.peer = None;
        let config = HubConfig {
            profiles: vec![peer, normal],
            ..HubConfig::from_map(&HashMap::new()).unwrap()
        };
        assert_eq!(peer_from_config(&config, "remote").unwrap().name, "remote");
        assert_eq!(
            peer_from_config(&config, "missing").unwrap_err(),
            "no such peer: missing"
        );
        assert_eq!(
            peer_from_config(&config, "local").unwrap_err(),
            "profile local is not a peer"
        );
    }

    #[test]
    fn peer_lines_redacts_keys_and_omits_normal_profiles() {
        let peer = peer_profile(
            "remote",
            "https://peer.example",
            "secret".into(),
            false,
            true,
        );
        let mut normal = peer_profile(
            "local",
            "http://localhost:8080",
            String::new(),
            false,
            false,
        );
        normal.peer = None;
        let config = HubConfig {
            profiles: vec![peer, normal],
            ..HubConfig::from_map(&HashMap::new()).unwrap()
        };
        let lines = peer_lines(&config).unwrap();
        assert_eq!(
            lines,
            ["remote\thttps://peer.example/v1\tsmart-auto=true\tkey=set"]
        );
        assert!(!lines[0].contains("secret"));
    }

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
