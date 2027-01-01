use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::process::ExitCode;

use crate::app::{run_gui, ClientUiConfig, ConnectConfig, ConnectTarget};
use crate::config::{
    default_config_path, format_profiles_list, load_config, parse_cli_args, resolve_options,
    save_config, usage_text,
};
use wlcast_core::webrtc::{ConnectOptions, TlsClientConfig};
use wlcast_core::{is_iroh_target, IrohRelayConfig};

pub fn main_cli() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("wlcast: {msg}");
            ExitCode::FAILURE
        }
    }
}

pub fn main_gui() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            report_gui_error(&msg);
            ExitCode::FAILURE
        }
    }
}

fn report_gui_error(msg: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

        let wide: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(wide.as_ptr()),
                w!("wlcast"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("wlcast: {msg}");
    }
}

pub fn run() -> Result<(), String> {
    let cli = parse_cli_args(std::env::args().skip(1))?;

    if cli.show_help {
        print!("{}", usage_text());
        return Ok(());
    }
    if cli.show_version {
        println!("wlcast {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let cfg_path = cli.config_path.clone().or_else(default_config_path);
    let mut cfg_file = match cfg_path.as_deref() {
        Some(p) => load_config(p)?,
        None => Default::default(),
    };

    if cli.list_profiles {
        let display_path = cfg_path
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("config.toml"));
        print!("{}", format_profiles_list(&cfg_file, display_path));
        return Ok(());
    }

    let env_token = std::env::var("WLCAST_TOKEN")
        .or_else(|_| std::env::var("SEAM_TOKEN"))
        .ok()
        .filter(|s| !s.is_empty());

    let mut env_remote_url_domains = Vec::new();
    if let Ok(domains) = std::env::var("WLCAST_REMOTE_URL_DOMAINS")
        .or_else(|_| std::env::var("SEAM_REMOTE_URL_DOMAINS"))
    {
        for d in domains.split(',') {
            let d = d.trim();
            if !d.is_empty() {
                env_remote_url_domains.push(d.to_string());
            }
        }
    }

    let resolved = resolve_options(&cli, &cfg_file, env_token, env_remote_url_domains)?;

    if let Some(profile_name) = cli.save_profile.as_deref() {
        let path = cfg_path
            .as_deref()
            .ok_or_else(|| "cannot determine config directory to save profile".to_string())?;
        cfg_file
            .profiles
            .insert(profile_name.to_string(), resolved.to_profile());
        if cfg_file.default_profile.is_none() {
            cfg_file.default_profile = Some(profile_name.to_string());
        }
        save_config(path, &cfg_file)?;
        eprintln!("Saved profile '{profile_name}' to {}", path.display());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let connect_cfg = if is_iroh_target(&resolved.server) {
        let relay = if resolved.iroh_relays.len() == 1
            && resolved.iroh_relays[0].eq_ignore_ascii_case("disabled")
        {
            IrohRelayConfig::Disabled
        } else if !resolved.iroh_relays.is_empty() {
            IrohRelayConfig::Custom(resolved.iroh_relays.clone())
        } else {
            IrohRelayConfig::Default
        };
        let options = ConnectOptions {
            auth_token: resolved.auth_token,
            tls: None,
            mic_enabled: resolved.mic_enabled,
            decoder: resolved.decoder,
            ..ConnectOptions::default()
        };
        tracing::info!(
            "wlcast {} connecting over iroh QUIC (mic={} cmd_as_ctrl={}) ...",
            env!("CARGO_PKG_VERSION"),
            resolved.mic_enabled,
            resolved.swap_super_ctrl
        );
        ConnectConfig {
            target: ConnectTarget::Iroh {
                ticket: resolved.server,
                relay,
            },
            options,
        }
    } else {
        let (server, server_name, url_tls) = parse_server_arg(&resolved.server)?;
        let tls_enabled = resolved.use_tls || url_tls;
        let tls = if tls_enabled {
            Some(TlsClientConfig {
                server_name,
                ca_cert_path: resolved.tls_ca,
                insecure_skip_verify: resolved.tls_insecure,
            })
        } else {
            None
        };

        let options = ConnectOptions {
            auth_token: resolved.auth_token,
            tls,
            mic_enabled: resolved.mic_enabled,
            decoder: resolved.decoder,
            ..ConnectOptions::default()
        };

        let local_ip = resolved
            .local_ip
            .unwrap_or_else(|| detect_outbound_ip(server));
        tracing::info!(
            "wlcast {} connecting to wlcast-server at {server} from local IP {local_ip} (tls={} mic={} cmd_as_ctrl={}) ...",
            env!("CARGO_PKG_VERSION"),
            tls_enabled,
            resolved.mic_enabled,
            resolved.swap_super_ctrl
        );
        ConnectConfig {
            target: ConnectTarget::WebRtc { server, local_ip },
            options,
        }
    };

    let conn = connect_cfg
        .connect()
        .map_err(|e| format!("connection failed: {e}"))?;
    let ui_cfg = ClientUiConfig {
        exit_when_empty: resolved.exit_when_empty,
        local_url_open: resolved.local_url_open,
        remote_url_domains: resolved.remote_url_domains,
        swap_super_ctrl: resolved.swap_super_ctrl,
    };
    run_gui(conn, connect_cfg, ui_cfg, resolved.force_software)
}

fn parse_server_arg(raw: &str) -> Result<(SocketAddr, String, bool), String> {
    let (url_tls, rest) = if let Some(s) = raw.strip_prefix("https://") {
        (true, s)
    } else if let Some(s) = raw.strip_prefix("http://") {
        (false, s)
    } else {
        (false, raw)
    };
    let host_port = rest.split('/').next().unwrap_or(rest);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or(host_port)
            .trim_start_matches('[')
            .to_string()
    } else {
        host_port
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
            .to_string()
    };
    let addr = host_port
        .parse::<SocketAddr>()
        .or_else(|_| {
            host_port
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.next())
                .ok_or_else(|| format!("invalid server address '{raw}' (expected host:port)"))
        })?;
    Ok((addr, host, url_tls))
}

fn detect_outbound_ip(target: SocketAddr) -> IpAddr {
    let bind_any: SocketAddr = if target.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    if let Ok(sock) = std::net::UdpSocket::bind(bind_any) {
        if sock.connect(target).is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return addr.ip();
            }
        }
    }
    "127.0.0.1".parse().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_https_and_bare_server_args() {
        let (addr, host, tls) = parse_server_arg("https://127.0.0.1:9443/path").unwrap();
        assert_eq!(addr.port(), 9443);
        assert_eq!(host, "127.0.0.1");
        assert!(tls);

        let (addr2, host2, tls2) = parse_server_arg("127.0.0.1:9000").unwrap();
        assert_eq!(addr2.port(), 9000);
        assert_eq!(host2, "127.0.0.1");
        assert!(!tls2);

        assert!(parse_server_arg("not-a-valid-address").is_err());
    }
}
