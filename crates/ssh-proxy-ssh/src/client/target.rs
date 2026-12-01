use super::Target;
use anyhow::{Result, anyhow, bail};
use ssh_proxy_core::intent::SshTargetIntent;
use std::path::{Path, PathBuf};
use tracing::warn;

#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the public resolver signature for callers with individual SSH options."
)]
pub fn resolve_target(
    target: &str,
    ssh_args: &[String],
    user_arg: Option<String>,
    port_arg: Option<u16>,
    identities_arg: Vec<PathBuf>,
    config_arg: Option<PathBuf>,
    known_hosts_arg: Option<PathBuf>,
    accept_new: bool,
    insecure_ignore_host_key: bool,
    jump_args: Vec<String>,
) -> Result<Target> {
    let (user_from_target, host_part, port_from_target) = parse_target(target);
    let default_known_hosts = if insecure_ignore_host_key {
        Some(PathBuf::from("NUL"))
    } else {
        known_hosts_arg.clone()
    };
    let config_home = config_arg.as_deref().and_then(config_home_from_path);
    let mut resolved = Target {
        alias: host_part.clone(),
        host: host_part,
        port: 22,
        user: whoami::username().unwrap_or_else(|_| "root".to_string()),
        identities: Vec::new(),
        known_hosts: default_known_hosts.clone(),
        accept_new: accept_new || insecure_ignore_host_key,
        insecure_ignore_host_key,
        jumps: Vec::new(),
        jump_specs: Vec::new(),
    };

    apply_config(&mut resolved, config_arg.as_deref())?;
    apply_ssh_args(&mut resolved, ssh_args)?;

    if let Some(user) = user_from_target.or(user_arg) {
        resolved.user = user;
    }
    if let Some(port) = port_from_target.or(port_arg) {
        resolved.port = port;
    }
    if !identities_arg.is_empty() {
        resolved.identities = identities_arg;
    }
    add_config_home_default_identities(&mut resolved, config_home.as_deref());
    let jump_specs = if jump_args.is_empty() {
        resolved.jump_specs.clone()
    } else {
        jump_args
    };
    resolved.jumps = resolve_jumps(
        &jump_specs,
        config_arg.as_deref(),
        default_known_hosts,
        resolved.accept_new,
        resolved.insecure_ignore_host_key,
    )?;
    if resolved.host.is_empty() {
        bail!("empty SSH host");
    }
    Ok(resolved)
}

pub fn resolve_intent_target(intent: &SshTargetIntent) -> Result<Target> {
    if intent.requires_external_ssh() {
        reject_external_ssh_command()?;
    }
    resolve_target(
        &intent.target,
        &intent.ssh_args,
        intent.user.clone(),
        intent.port,
        intent.identity.clone(),
        intent.config.clone(),
        intent.known_hosts.clone(),
        intent.accept_new,
        intent.insecure_ignore_host_key,
        intent.jump.clone(),
    )
}

fn reject_external_ssh_command() -> Result<()> {
    bail!(
        "--ssh-command cannot be executed by russh; use --ssh-arg/-F/-i/-p/--user or ~/.ssh/config"
    )
}

fn parse_target(target: &str) -> (Option<String>, String, Option<u16>) {
    let (user, rest) = match target.rsplit_once('@') {
        Some((user, rest)) => (Some(user.to_string()), rest),
        None => (None, target),
    };
    let (host, port) = if let Some((host, suffix)) =
        rest.strip_prefix('[').and_then(|s| s.split_once(']'))
    {
        (
            host.to_string(),
            suffix.strip_prefix(':').and_then(|p| p.parse().ok()),
        )
    } else if let Some((host, port)) = rest.split_once(':').filter(|(_, port)| !port.contains(':'))
    {
        (host.to_string(), port.parse().ok())
    } else {
        (rest.to_string(), None)
    };
    (user, host, port)
}

fn apply_config(target: &mut Target, config_path: Option<&Path>) -> Result<()> {
    let path = config_path
        .map(Path::to_path_buf)
        .or_else(|| dirs::home_dir().map(|home| home.join(".ssh").join("config")));
    let Some(path) = path else {
        return Ok(());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let config_home = config_home_from_path(&path);

    let mut seen = std::collections::HashSet::new();
    let mut active = true;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = split_directive(line);
        if key.eq_ignore_ascii_case("Host") {
            active = !value
                .split_whitespace()
                .filter_map(|p| p.strip_prefix('!'))
                .any(|p| wildcard_match(p, &target.alias))
                && value
                    .split_whitespace()
                    .any(|pattern| host_pattern_matches(pattern, &target.alias));
            continue;
        }
        if !active {
            continue;
        }
        let key = key.to_ascii_lowercase();
        if key != "identityfile" && !seen.insert(key.clone()) {
            continue;
        }
        match key.as_str() {
            "hostname" => target.host = expand_ssh_tokens(value, target),
            "user" => target.user = expand_ssh_tokens(value, target),
            "port" => {
                if let Ok(port) = value.parse() {
                    target.port = port;
                }
            }
            "identityfile" => target.identities.push(expand_path_from_config(
                &expand_ssh_tokens(value, target),
                config_home.as_deref(),
            )),
            "userknownhostsfile" => {
                target.known_hosts = Some(expand_path_from_config(
                    &expand_ssh_tokens(value, target),
                    config_home.as_deref(),
                ))
            }
            "stricthostkeychecking" if value.eq_ignore_ascii_case("accept-new") => {
                target.accept_new = true;
            }
            "stricthostkeychecking" if value.eq_ignore_ascii_case("no") => {
                target.accept_new = true;
                target.known_hosts = Some(PathBuf::from("NUL"));
                target.insecure_ignore_host_key = true;
            }
            "proxyjump" => {
                if !value.eq_ignore_ascii_case("none") {
                    target.jump_specs = value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                }
            }
            "proxycommand" => {
                bail!(
                    "unsupported OpenSSH ProxyCommand requires explicit external SSH compatibility"
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn config_home_from_path(path: &Path) -> Option<PathBuf> {
    let ssh_dir = path.parent()?;
    let name = ssh_dir.file_name()?.to_string_lossy();
    if !name.eq_ignore_ascii_case(".ssh") {
        return None;
    }
    ssh_dir.parent().map(Path::to_path_buf)
}

fn split_directive(line: &str) -> (&str, &str) {
    if let Some((key, value)) = line.split_once(char::is_whitespace) {
        (key.trim(), value.trim().trim_matches('"'))
    } else if let Some((key, value)) = line.split_once('=') {
        (key.trim(), value.trim().trim_matches('"'))
    } else {
        (line, "")
    }
}

fn host_pattern_matches(pattern: &str, host: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern.starts_with('!') {
        return false;
    }
    wildcard_match(pattern, host)
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let value = value.as_bytes();
    let mut matched = vec![false; value.len() + 1];
    matched[0] = true;
    for token in pattern.bytes() {
        if token == b'*' {
            for i in 1..matched.len() {
                matched[i] |= matched[i - 1];
            }
        } else {
            for i in (1..matched.len()).rev() {
                matched[i] =
                    matched[i - 1] && (token == b'?' || token.eq_ignore_ascii_case(&value[i - 1]));
            }
            matched[0] = false;
        }
    }
    matched[value.len()]
}

fn expand_ssh_tokens(value: &str, target: &Target) -> String {
    value
        .replace("%h", &target.host)
        .replace("%n", &target.alias)
        .replace("%p", &target.port.to_string())
        .replace("%r", &target.user)
}

fn expand_path(value: &str) -> PathBuf {
    expand_path_from_config(value, None)
}

fn expand_path_from_config(value: &str, config_home: Option<&Path>) -> PathBuf {
    if let Some(stripped) = value.strip_prefix("~/") {
        if let Some(home) = config_home {
            return home.join(stripped);
        }
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    PathBuf::from(value)
}

fn apply_ssh_args(target: &mut Target, args: &[String]) -> Result<()> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-l" | "-i" | "-p" | "-F" | "-o" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("missing value after {arg}"))?;
                apply_ssh_option(target, arg, value)?;
            }
            _ if arg.starts_with("-l") && arg.len() > 2 => target.user = arg[2..].to_string(),
            _ if arg.starts_with("-i") && arg.len() > 2 => {
                target.identities.push(expand_path(&arg[2..]))
            }
            _ if arg.starts_with("-p") && arg.len() > 2 => target.port = arg[2..].parse()?,
            _ if arg.starts_with("-o") && arg.len() > 2 => apply_o_option(target, &arg[2..])?,
            _ => warn!(arg = %arg, "unsupported --ssh-arg ignored by russh mode"),
        }
    }
    Ok(())
}

fn apply_ssh_option(target: &mut Target, arg: &str, value: &str) -> Result<()> {
    match arg {
        "-l" => target.user = value.to_string(),
        "-i" => target.identities.push(expand_path(value)),
        "-p" => target.port = value.parse()?,
        "-F" => apply_config(target, Some(Path::new(value)))?,
        "-o" => apply_o_option(target, value)?,
        _ => {}
    }
    Ok(())
}

fn apply_o_option(target: &mut Target, value: &str) -> Result<()> {
    let (key, val) = value
        .split_once('=')
        .ok_or_else(|| anyhow!("unsupported -o format: {value}"))?;
    match key.to_ascii_lowercase().as_str() {
        "hostname" => target.host = val.to_string(),
        "user" => target.user = val.to_string(),
        "port" => target.port = val.parse()?,
        "identityfile" => target.identities.push(expand_path(val)),
        "userknownhostsfile" => target.known_hosts = Some(expand_path(val)),
        "stricthostkeychecking" if val.eq_ignore_ascii_case("accept-new") => {
            target.accept_new = true
        }
        "stricthostkeychecking" if val.eq_ignore_ascii_case("no") => {
            target.accept_new = true;
            target.known_hosts = Some(PathBuf::from("NUL"));
            target.insecure_ignore_host_key = true;
        }
        "proxyjump" if !val.eq_ignore_ascii_case("none") => {
            target.jump_specs = val
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        _ => warn!(option = %key, "unsupported -o option ignored by russh mode"),
    }
    Ok(())
}

fn resolve_jumps(
    specs: &[String],
    config_path: Option<&Path>,
    known_hosts: Option<PathBuf>,
    accept_new: bool,
    insecure_ignore_host_key: bool,
) -> Result<Vec<Target>> {
    let mut jumps = Vec::new();
    for spec in specs {
        if spec.eq_ignore_ascii_case("none") {
            continue;
        }
        for hop in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (user_from_target, host_part, port_from_target) = parse_target(hop);
            let mut target = Target {
                alias: host_part.clone(),
                host: host_part,
                port: 22,
                user: whoami::username().unwrap_or_else(|_| "root".to_string()),
                identities: Vec::new(),
                known_hosts: known_hosts.clone(),
                accept_new,
                insecure_ignore_host_key,
                jumps: Vec::new(),
                jump_specs: Vec::new(),
            };
            apply_config(&mut target, config_path)?;
            if let Some(user) = user_from_target {
                target.user = user;
            }
            if let Some(port) = port_from_target {
                target.port = port;
            }
            let config_home = config_path.and_then(config_home_from_path);
            add_config_home_default_identities(&mut target, config_home.as_deref());
            target.jumps.clear();
            target.jump_specs.clear();
            jumps.push(target);
        }
    }
    Ok(jumps)
}

fn add_config_home_default_identities(target: &mut Target, config_home: Option<&Path>) {
    if !target.identities.is_empty() {
        return;
    }
    let Some(home) = config_home else {
        return;
    };
    target.identities.extend(
        openssh_default_identity_candidates(home)
            .into_iter()
            .filter(|path| path.exists()),
    );
}

pub fn openssh_default_identity_candidates(home: &Path) -> Vec<PathBuf> {
    [
        "id_rsa",
        "id_ecdsa",
        "id_ecdsa_sk",
        "id_ed25519",
        "id_ed25519_sk",
        "id_xmss",
        "id_dsa",
    ]
    .into_iter()
    .map(|name| home.join(".ssh").join(name))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_jump_chain() {
        let target = resolve_target(
            "user@example.com:2222",
            &[],
            None,
            None,
            Vec::new(),
            None,
            None,
            false,
            false,
            vec!["alice@jump1:2200,jump2".to_string()],
        )
        .unwrap();

        assert_eq!(target.user, "user");
        assert_eq!(target.host, "example.com");
        assert_eq!(target.port, 2222);
        assert_eq!(target.jumps.len(), 2);
        assert_eq!(target.jumps[0].user, "alice");
        assert_eq!(target.jumps[0].host, "jump1");
        assert_eq!(target.jumps[0].port, 2200);
        assert_eq!(target.jumps[1].host, "jump2");
    }

    #[test]
    fn parses_bracketed_ipv6_with_user_and_port() {
        assert_eq!(
            parse_target("user@[::1]:2222"),
            (Some("user".into()), "::1".into(), Some(2222))
        );
        assert_eq!(parse_target("::1"), (None, "::1".into(), None));
    }

    #[test]
    fn host_blocks_honor_negation_and_first_matching_option() {
        let config_dir = tempfile::tempdir().unwrap();
        let path = config_dir.path().join("config");
        std::fs::write(&path, "Host a*b? !aab0\n Port 2201\nHost *\n Port 2202\n").unwrap();
        for (alias, expected_port) in [("aabb1", 2201), ("aab0", 2202), ("ab", 2202)] {
            let mut intent = SshTargetIntent::new(alias);
            intent.config = Some(path.clone());
            assert_eq!(resolve_intent_target(&intent).unwrap().port, expected_port);
        }
    }

    #[test]
    fn expands_config_relative_home_paths() {
        let home = Path::new("C:/Users/whl");
        assert_eq!(
            expand_path_from_config("~/.ssh/id_ed25519", Some(home)),
            PathBuf::from("C:/Users/whl")
                .join(".ssh")
                .join("id_ed25519")
        );
        assert_eq!(
            config_home_from_path(Path::new("C:/Users/whl/.ssh/config")),
            Some(PathBuf::from("C:/Users/whl"))
        );
    }

    #[test]
    fn uses_config_home_default_identity_when_host_has_no_identity_file() {
        let base = std::env::temp_dir().join(format!(
            "ssh_proxy-config-home-identity-{}",
            std::process::id()
        ));
        let home = base.join("home");
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let config_path = ssh_dir.join("config");
        let identity_path = ssh_dir.join("id_rsa");
        std::fs::write(
            &config_path,
            "Host 125\n  HostName 172.18.116.125\n  User wenhongli\n",
        )
        .unwrap();
        std::fs::write(&identity_path, "not-a-real-key").unwrap();

        let target = resolve_target(
            "125",
            &[],
            None,
            None,
            Vec::new(),
            Some(config_path),
            None,
            false,
            false,
            Vec::new(),
        )
        .unwrap();

        assert_eq!(target.host, "172.18.116.125");
        assert_eq!(target.user, "wenhongli");
        assert_eq!(target.identities, vec![identity_path]);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn openssh_default_identity_order_matches_common_clients() {
        let home = Path::new("C:/Users/whl");
        assert_eq!(
            openssh_default_identity_candidates(home),
            vec![
                PathBuf::from("C:/Users/whl").join(".ssh").join("id_rsa"),
                PathBuf::from("C:/Users/whl").join(".ssh").join("id_ecdsa"),
                PathBuf::from("C:/Users/whl")
                    .join(".ssh")
                    .join("id_ecdsa_sk"),
                PathBuf::from("C:/Users/whl")
                    .join(".ssh")
                    .join("id_ed25519"),
                PathBuf::from("C:/Users/whl")
                    .join(".ssh")
                    .join("id_ed25519_sk"),
                PathBuf::from("C:/Users/whl").join(".ssh").join("id_xmss"),
                PathBuf::from("C:/Users/whl").join(".ssh").join("id_dsa"),
            ]
        );
    }
}
