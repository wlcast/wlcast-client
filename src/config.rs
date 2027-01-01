use std::collections::BTreeMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wlcast_core::decoder::DecoderKind;

/// Persistent client configuration stored in `~/.config/wlcast/config.toml`
/// (macOS: `~/Library/Application Support/wlcast/config.toml`,
/// Windows: `%APPDATA%\wlcast\config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileConfig>,
}

/// Named connection profile stored inside `config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ca: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_insecure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_when_empty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_url_open: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_url_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iroh_relays: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_cmd_as_ctrl: Option<bool>,
}

/// Parsed CLI command / options before merging with `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub show_help: bool,
    pub show_version: bool,
    pub list_profiles: bool,
    pub config_path: Option<PathBuf>,
    pub profile: Option<String>,
    pub save_profile: Option<String>,
    pub server: Option<String>,
    pub local_ip: Option<IpAddr>,
    pub token: Option<String>,
    pub tls: Option<bool>,
    pub tls_ca: Option<PathBuf>,
    pub tls_insecure: Option<bool>,
    pub mic: Option<bool>,
    pub software: Option<bool>,
    pub decoder: Option<DecoderKind>,
    pub exit_when_empty: Option<bool>,
    pub local_url_open: Option<bool>,
    pub remote_url_domains: Vec<String>,
    pub iroh_relays: Vec<String>,
    pub macos_cmd_as_ctrl: Option<bool>,
}

/// Final resolved runtime options produced by merging CLI flags, profile config,
/// environment variables, and platform defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOptions {
    pub server: String,
    pub local_ip: Option<IpAddr>,
    pub auth_token: Option<String>,
    pub use_tls: bool,
    pub tls_ca: Option<PathBuf>,
    pub tls_insecure: bool,
    pub mic_enabled: bool,
    pub force_software: bool,
    pub decoder: DecoderKind,
    pub exit_when_empty: bool,
    pub local_url_open: bool,
    pub remote_url_domains: Vec<String>,
    pub iroh_relays: Vec<String>,
    pub swap_super_ctrl: bool,
}

impl ResolvedOptions {
    pub fn to_profile(&self) -> ProfileConfig {
        ProfileConfig {
            server: Some(self.server.clone()),
            local_ip: self.local_ip.map(|ip| ip.to_string()),
            token: self.auth_token.clone(),
            tls: Some(self.use_tls),
            tls_ca: self.tls_ca.clone(),
            tls_insecure: Some(self.tls_insecure),
            mic: Some(self.mic_enabled),
            software: Some(self.force_software),
            decoder: Some(decoder_to_str(self.decoder).to_string()),
            exit_when_empty: Some(self.exit_when_empty),
            local_url_open: Some(self.local_url_open),
            remote_url_domains: self.remote_url_domains.clone(),
            iroh_relays: self.iroh_relays.clone(),
            macos_cmd_as_ctrl: Some(self.swap_super_ctrl),
        }
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("wlcast").join("config.toml"))
}

pub fn load_config(path: &Path) -> Result<ConfigFile, String> {
    if !path.exists() {
        return Ok(ConfigFile::default());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
    toml::from_str::<ConfigFile>(&text)
        .map_err(|e| format!("failed to parse config '{}': {e}", path.display()))
}

pub fn save_config(path: &Path, cfg: &ConfigFile) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir '{}': {e}", parent.display()))?;
    }
    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| format!("failed to serialize config: {e}"))?;

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("failed to open config '{}': {e}", path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to set permissions on '{}': {e}", path.display()))?;
        file.write_all(serialized.as_bytes())
            .map_err(|e| format!("failed to write config '{}': {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, serialized)
            .map_err(|e| format!("failed to write config '{}': {e}", path.display()))?;
    }
    Ok(())
}

pub fn format_profiles_list(cfg: &ConfigFile, path: &Path) -> String {
    if cfg.profiles.is_empty() {
        return format!(
            "No saved profiles in {}.\nSave one with: wlcast <ticket-or-host> --save-profile <name>",
            path.display()
        );
    }
    let mut out = format!("Saved profiles ({}):\n", path.display());
    for (name, p) in &cfg.profiles {
        let marker = if cfg.default_profile.as_deref() == Some(name.as_str()) {
            "*"
        } else {
            " "
        };
        let server = p.server.as_deref().unwrap_or("<unset>");
        let display_server = if server.starts_with("wlcast-iroh:") && server.chars().count() > 36 {
            let prefix: String = server.chars().take(36).collect();
            format!("{prefix}…")
        } else {
            server.to_string()
        };
        let token_flag = if p.token.as_deref().is_some_and(|t| !t.is_empty()) {
            " [token]"
        } else {
            ""
        };
        let tls_flag = if p.tls == Some(true) { " [tls]" } else { "" };
        out.push_str(&format!(
            "  {marker} {name}: {display_server}{tls_flag}{token_flag}\n"
        ));
    }
    out
}

pub fn usage_text() -> String {
    format!(
        "\
wlcast {ver} — Cross-platform desktop client for wlcast (WebRTC & iroh QUIC)

USAGE:
    wlcast [OPTIONS] [SERVER_OR_TICKET]

ARGS:
    [SERVER_OR_TICKET]        Server address (`host:port`, `https://host:port`) or
                              `wlcast-iroh:...` ticket. Optional when using a saved profile.

OPTIONS:
    -s, --server <TARGET>     Server address or `wlcast-iroh:...` ticket
    -p, --profile <NAME>      Load connection settings from saved profile
        --save-profile <NAME> Save resolved connection settings to profile in config.toml
        --list-profiles       List saved profiles and exit
        --config <PATH>       Use a custom config.toml path
    -t, --token <TOKEN>       Bearer auth token (env: WLCAST_TOKEN)
        --local-ip <IP>       Explicit local bind IP for WebRTC ICE host candidate
        --tls                 Enable HTTPS TLS for signaling
        --tls-ca <PATH>       Custom PEM CA bundle (implies --tls)
        --tls-insecure        Skip TLS certificate verification (implies --tls)
        --mic                 Enable local microphone forwarding
        --software            Force CPU softbuffer renderer instead of wgpu GPU
        --decoder <KIND>      H.264 decoder: auto | openh264 | videotoolbox | mf
        --exit-when-empty     Exit automatically when all remote windows close
        --no-local-url-open   Route remote app URLs back to remote browser
        --remote-url-domain <DOMAINS>
                              Comma-separated domains kept in remote browser
        --iroh-relay <URLS>   Comma-separated custom iroh relay URLs (or `disabled`)
        --macos-cmd-as-ctrl   Swap Super (Cmd) and Ctrl keys (default on macOS)
        --no-macos-cmd-as-ctrl
                              Disable Super (Cmd) <-> Ctrl swap
    -h, --help                Print help information
    -V, --version             Print version information

EXAMPLES:
    wlcast wlcast-iroh:eyJ... --save-profile home
    wlcast -p home
    wlcast https://devbox.example.com:9000 --token secret
",
        ver = env!("CARGO_PKG_VERSION")
    )
}

pub fn parse_cli_args<I, S>(iter: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cli = CliArgs::default();
    let mut args = iter.into_iter().map(|s| s.as_ref().to_string());

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.show_help = true,
            "-V" | "--version" => cli.show_version = true,
            "--list-profiles" => cli.list_profiles = true,
            "--config" => {
                let v = next_value(&mut args, "--config")?;
                cli.config_path = Some(PathBuf::from(v));
            }
            "-p" | "--profile" => {
                let v = next_value(&mut args, "--profile")?;
                cli.profile = Some(v);
            }
            "--save-profile" => {
                let v = next_value(&mut args, "--save-profile")?;
                validate_profile_name(&v)?;
                cli.save_profile = Some(v);
            }
            "-s" | "--server" => {
                let v = next_value(&mut args, "--server")?;
                cli.server = Some(v);
            }
            "--local-ip" => {
                let v = next_value(&mut args, "--local-ip")?;
                let ip = v
                    .parse::<IpAddr>()
                    .map_err(|e| format!("invalid --local-ip '{v}': {e}"))?;
                cli.local_ip = Some(ip);
            }
            "-t" | "--token" => {
                let v = next_value(&mut args, "--token")?;
                if !v.is_empty() {
                    cli.token = Some(v);
                }
            }
            "--tls" => cli.tls = Some(true),
            "--tls-ca" => {
                let v = next_value(&mut args, "--tls-ca")?;
                cli.tls = Some(true);
                cli.tls_ca = Some(PathBuf::from(v));
            }
            "--tls-insecure" => {
                cli.tls = Some(true);
                cli.tls_insecure = Some(true);
            }
            "--mic" => cli.mic = Some(true),
            "--software" => cli.software = Some(true),
            "--decoder" => {
                let v = next_value(&mut args, "--decoder")?;
                let dec = v
                    .parse::<DecoderKind>()
                    .map_err(|e| format!("invalid --decoder '{v}': {e}"))?;
                cli.decoder = Some(dec);
            }
            "--exit-when-empty" => cli.exit_when_empty = Some(true),
            "--no-local-url-open" => cli.local_url_open = Some(false),
            "--remote-url-domain" => {
                let v = next_value(&mut args, "--remote-url-domain")?;
                for part in v.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        cli.remote_url_domains.push(p.to_string());
                    }
                }
            }
            "--iroh-relay" => {
                let v = next_value(&mut args, "--iroh-relay")?;
                for part in v.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        cli.iroh_relays.push(p.to_string());
                    }
                }
            }
            "--macos-cmd-as-ctrl" => cli.macos_cmd_as_ctrl = Some(true),
            "--no-macos-cmd-as-ctrl" => cli.macos_cmd_as_ctrl = Some(false),
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown option '{other}'. Run `wlcast --help` for usage."
                ));
            }
            positional => {
                if cli.server.is_some() {
                    return Err(format!(
                        "unexpected positional argument '{positional}' (server already set)"
                    ));
                }
                cli.server = Some(positional.to_string());
            }
        }
    }

    Ok(cli)
}

/// Merge CLI arguments, selected (or default) profile from `config.toml`,
/// environment variables, and platform defaults into `ResolvedOptions`.
pub fn resolve_options(
    cli: &CliArgs,
    cfg: &ConfigFile,
    env_token: Option<String>,
    env_remote_url_domains: Vec<String>,
) -> Result<ResolvedOptions, String> {
    let profile: Option<&ProfileConfig> = if let Some(name) = cli.profile.as_deref() {
        Some(
            cfg.profiles
                .get(name)
                .ok_or_else(|| format!("profile '{name}' not found in config"))?,
        )
    } else if cli.server.is_none() {
        // When no explicit server is passed, fall back to default_profile if configured.
        cfg.default_profile
            .as_deref()
            .and_then(|name| cfg.profiles.get(name))
    } else {
        None
    };

    let server = cli
        .server
        .clone()
        .or_else(|| profile.and_then(|p| p.server.clone()))
        .ok_or_else(|| {
            "no server or iroh ticket specified and no default profile configured.\n\
             Usage: wlcast <ticket-or-host:port> (or run `wlcast --help`)"
                .to_string()
        })?;

    let local_ip = match cli.local_ip {
        Some(ip) => Some(ip),
        None => match profile.and_then(|p| p.local_ip.as_deref()) {
            Some(s) if !s.trim().is_empty() => Some(
                s.trim()
                    .parse::<IpAddr>()
                    .map_err(|e| format!("invalid local_ip '{s}' in profile: {e}"))?,
            ),
            _ => None,
        },
    };

    let auth_token = cli
        .token
        .clone()
        .or_else(|| profile.and_then(|p| p.token.clone()))
        .or(env_token)
        .filter(|s| !s.is_empty());

    let tls_ca = cli
        .tls_ca
        .clone()
        .or_else(|| profile.and_then(|p| p.tls_ca.clone()));
    let tls_insecure = cli
        .tls_insecure
        .or_else(|| profile.and_then(|p| p.tls_insecure))
        .unwrap_or(false);
    let use_tls = cli
        .tls
        .or_else(|| profile.and_then(|p| p.tls))
        .unwrap_or(false)
        || tls_ca.is_some()
        || tls_insecure;

    let mic_enabled = cli
        .mic
        .or_else(|| profile.and_then(|p| p.mic))
        .unwrap_or(false);
    let force_software = cli
        .software
        .or_else(|| profile.and_then(|p| p.software))
        .unwrap_or(false);

    let decoder = match cli.decoder {
        Some(d) => d,
        None => match profile.and_then(|p| p.decoder.as_deref()) {
            Some(s) => s
                .parse::<DecoderKind>()
                .map_err(|e| format!("invalid decoder '{s}' in profile: {e}"))?,
            None => DecoderKind::Auto,
        },
    };

    let exit_when_empty = cli
        .exit_when_empty
        .or_else(|| profile.and_then(|p| p.exit_when_empty))
        .unwrap_or(false);
    let local_url_open = cli
        .local_url_open
        .or_else(|| profile.and_then(|p| p.local_url_open))
        .unwrap_or(true);

    let mut remote_url_domains = env_remote_url_domains;
    if let Some(p) = profile {
        for d in &p.remote_url_domains {
            if !remote_url_domains.contains(d) {
                remote_url_domains.push(d.clone());
            }
        }
    }
    for d in &cli.remote_url_domains {
        if !remote_url_domains.contains(d) {
            remote_url_domains.push(d.clone());
        }
    }

    let iroh_relays = if !cli.iroh_relays.is_empty() {
        cli.iroh_relays.clone()
    } else if let Some(p) = profile {
        p.iroh_relays.clone()
    } else {
        Vec::new()
    };

    let swap_super_ctrl = cli
        .macos_cmd_as_ctrl
        .or_else(|| profile.and_then(|p| p.macos_cmd_as_ctrl))
        .unwrap_or(cfg!(target_os = "macos"));

    Ok(ResolvedOptions {
        server,
        local_ip,
        auth_token,
        use_tls,
        tls_ca,
        tls_insecure,
        mic_enabled,
        force_software,
        decoder,
        exit_when_empty,
        local_url_open,
        remote_url_domains,
        iroh_relays,
        swap_super_ctrl,
    })
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}. Run `wlcast --help` for usage."))
}

fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid profile name '{name}': use only letters, digits, '-', '_', '.'"
        ));
    }
    Ok(())
}

fn decoder_to_str(d: DecoderKind) -> &'static str {
    match d {
        DecoderKind::Auto => "auto",
        DecoderKind::OpenH264 => "openh264",
        DecoderKind::VideoToolbox => "videotoolbox",
        DecoderKind::MediaFoundation => "mf",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_positional_ticket_and_flags() {
        let cli = parse_cli_args([
            "wlcast-iroh:abc123",
            "--token",
            "tok",
            "--mic",
            "--save-profile",
            "home",
            "--macos-cmd-as-ctrl",
        ])
        .unwrap();
        assert_eq!(cli.server.as_deref(), Some("wlcast-iroh:abc123"));
        assert_eq!(cli.token.as_deref(), Some("tok"));
        assert_eq!(cli.mic, Some(true));
        assert_eq!(cli.save_profile.as_deref(), Some("home"));
        assert_eq!(cli.macos_cmd_as_ctrl, Some(true));
    }

    #[test]
    fn rejects_unknown_flag_and_missing_value() {
        assert!(parse_cli_args(["--bogus"]).is_err());
        assert!(parse_cli_args(["--server"]).is_err());
        assert!(parse_cli_args(["--save-profile", "bad/name"]).is_err());
    }

    #[test]
    fn resolves_profile_with_cli_override() {
        let mut cfg = ConfigFile {
            default_profile: Some("office".into()),
            profiles: BTreeMap::new(),
        };
        cfg.profiles.insert(
            "office".into(),
            ProfileConfig {
                server: Some("10.0.0.5:9000".into()),
                token: Some("profile-token".into()),
                tls: Some(true),
                macos_cmd_as_ctrl: Some(true),
                ..Default::default()
            },
        );

        let cli = parse_cli_args(["-p", "office", "--token", "cli-token", "--no-macos-cmd-as-ctrl"])
            .unwrap();
        let resolved = resolve_options(&cli, &cfg, Some("env-token".into()), vec![]).unwrap();
        assert_eq!(resolved.server, "10.0.0.5:9000");
        assert_eq!(resolved.auth_token.as_deref(), Some("cli-token"));
        assert!(resolved.use_tls);
        assert!(!resolved.swap_super_ctrl);
    }

    #[test]
    fn falls_back_to_default_profile_when_no_server_given() {
        let mut cfg = ConfigFile {
            default_profile: Some("home".into()),
            profiles: BTreeMap::new(),
        };
        cfg.profiles.insert(
            "home".into(),
            ProfileConfig {
                server: Some("wlcast-iroh:xyz".into()),
                ..Default::default()
            },
        );

        let cli = parse_cli_args(Vec::<&str>::new()).unwrap();
        let resolved = resolve_options(&cli, &cfg, None, vec![]).unwrap();
        assert_eq!(resolved.server, "wlcast-iroh:xyz");
    }

    #[test]
    fn config_roundtrip_save_and_load() {
        let dir = std::env::temp_dir().join(format!("wlcast-cfg-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);

        let mut cfg = ConfigFile {
            default_profile: Some("dev".into()),
            profiles: BTreeMap::new(),
        };
        cfg.profiles.insert(
            "dev".into(),
            ProfileConfig {
                server: Some("https://dev.local:9000".into()),
                token: Some("s3cr3t".into()),
                tls: Some(true),
                remote_url_domains: vec!["*.internal".into()],
                ..Default::default()
            },
        );

        save_config(&path, &cfg).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded, cfg);

        let listed = format_profiles_list(&loaded, &path);
        assert!(listed.contains("* dev:"));
        assert!(listed.contains("[token]"));
        assert!(!listed.contains("s3cr3t"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_profiles_list_truncates_multibyte_iroh_ticket_safely() {
        let mut cfg = ConfigFile::default();
        cfg.profiles.insert(
            "utf8".into(),
            ProfileConfig {
                server: Some(format!("wlcast-iroh:{}", "中".repeat(40))),
                ..Default::default()
            },
        );
        let listed = format_profiles_list(&cfg, Path::new("config.toml"));
        assert!(listed.contains("utf8: wlcast-iroh:"));
        assert!(listed.contains('…'));
    }

    #[test]
    fn save_config_handles_bare_filename_without_parent_dir() {
        let bare = PathBuf::from(format!("wlcast-bare-test-{}.toml", std::process::id()));
        let cfg = ConfigFile::default();
        let res = save_config(&bare, &cfg);
        let _ = fs::remove_file(&bare);
        assert!(res.is_ok(), "save_config failed on bare filename: {res:?}");
    }
}
