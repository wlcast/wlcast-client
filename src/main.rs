use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;

use wlcast_cli::app::{run_gui, ClientUiConfig, ConnectConfig, ConnectTarget};
use wlcast_core::decoder::DecoderKind;
use wlcast_core::webrtc::{ConnectOptions, TlsClientConfig};
use wlcast_core::{is_iroh_target, IrohRelayConfig};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let mut server_arg = "127.0.0.1:9000".to_string();
    let mut local_ip: Option<IpAddr> = None;
    let mut auth_token: Option<String> = std::env::var("WLCAST_TOKEN")
        .or_else(|_| std::env::var("SEAM_TOKEN"))
        .ok()
        .filter(|s| !s.is_empty());
    let mut force_software = false;
    let mut use_tls = false;
    let mut tls_ca: Option<PathBuf> = None;
    let mut tls_insecure = false;
    let mut mic_enabled = false;
    let mut decoder = DecoderKind::Auto;
    let mut exit_when_empty = false;
    let mut local_url_open = true;
    let mut remote_url_domains: Vec<String> = Vec::new();
    let mut iroh_relays: Vec<String> = Vec::new();
    if let Ok(domains) = std::env::var("WLCAST_REMOTE_URL_DOMAINS")
        .or_else(|_| std::env::var("SEAM_REMOTE_URL_DOMAINS"))
    {
        for d in domains.split(',') {
            let d = d.trim();
            if !d.is_empty() {
                remote_url_domains.push(d.to_string());
            }
        }
    }

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => {
                if let Some(v) = args.next() {
                    server_arg = v;
                }
            }
            "--local-ip" => {
                if let Some(v) = args.next() {
                    local_ip = Some(v.parse().expect("invalid --local-ip"));
                }
            }
            "--token" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        auth_token = Some(v);
                    }
                }
            }
            "--tls" => use_tls = true,
            "--tls-ca" => {
                if let Some(v) = args.next() {
                    use_tls = true;
                    tls_ca = Some(PathBuf::from(v));
                }
            }
            "--tls-insecure" => {
                use_tls = true;
                tls_insecure = true;
            }
            "--mic" => mic_enabled = true,
            "--software" => force_software = true,
            "--decoder" => {
                if let Some(v) = args.next() {
                    decoder = v.parse().expect("invalid --decoder");
                }
            }
            "--exit-when-empty" => exit_when_empty = true,
            "--no-local-url-open" => local_url_open = false,
            "--remote-url-domain" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            remote_url_domains.push(p.to_string());
                        }
                    }
                }
            }
            "--iroh-relay" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            iroh_relays.push(p.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let connect_cfg = if is_iroh_target(&server_arg) {
        let relay = if iroh_relays.len() == 1 && iroh_relays[0].eq_ignore_ascii_case("disabled") {
            IrohRelayConfig::Disabled
        } else if !iroh_relays.is_empty() {
            IrohRelayConfig::Custom(iroh_relays)
        } else {
            IrohRelayConfig::Default
        };
        let options = ConnectOptions {
            auth_token,
            tls: None,
            mic_enabled,
            decoder,
            ..ConnectOptions::default()
        };
        tracing::info!(
            "wlcast {} connecting over iroh QUIC (mic={}) ...",
            env!("CARGO_PKG_VERSION"),
            mic_enabled
        );
        ConnectConfig {
            target: ConnectTarget::Iroh {
                ticket: server_arg,
                relay,
            },
            options,
        }
    } else {
        let (server, server_name, url_tls) = parse_server_arg(&server_arg);
        let tls_enabled = use_tls || url_tls;
        let tls = if tls_enabled {
            Some(TlsClientConfig {
                server_name,
                ca_cert_path: tls_ca,
                insecure_skip_verify: tls_insecure,
            })
        } else {
            None
        };

        let options = ConnectOptions {
            auth_token,
            tls,
            mic_enabled,
            decoder,
            ..ConnectOptions::default()
        };

        let local_ip = local_ip.unwrap_or_else(|| detect_outbound_ip(server));
        tracing::info!(
            "wlcast {} connecting to wlcast-server at {server} from local IP {local_ip} (tls={} mic={}) ...",
            env!("CARGO_PKG_VERSION"),
            tls_enabled,
            mic_enabled
        );
        ConnectConfig {
            target: ConnectTarget::WebRtc { server, local_ip },
            options,
        }
    };

    let conn = connect_cfg.connect().expect("connection failed");
    let ui_cfg = ClientUiConfig {
        exit_when_empty,
        local_url_open,
        remote_url_domains,
    };
    run_gui(conn, connect_cfg, ui_cfg, force_software).expect("GUI exited with error");
}

fn parse_server_arg(raw: &str) -> (SocketAddr, String, bool) {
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
                .ok_or_else(|| format!("invalid --server '{raw}'"))
        })
        .expect("invalid --server host:port");
    (addr, host, url_tls)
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
