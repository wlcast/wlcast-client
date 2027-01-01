use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("wlcast-{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wlcast_bin() -> &'static str {
    env!("CARGO_BIN_EXE_wlcast")
}

#[test]
fn cli_help_and_version_exit_zero() {
    let help = Command::new(wlcast_bin())
        .arg("--help")
        .output()
        .expect("run wlcast --help");
    assert!(
        help.status.success(),
        "expected --help exit 0, stderr={}",
        String::from_utf8_lossy(&help.stderr)
    );
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--save-profile"), "help missing --save-profile");
    assert!(stdout.contains("--list-profiles"), "help missing --list-profiles");

    let ver = Command::new(wlcast_bin())
        .arg("--version")
        .output()
        .expect("run wlcast --version");
    assert!(ver.status.success(), "expected --version exit 0");
    let vout = String::from_utf8_lossy(&ver.stdout);
    assert!(vout.starts_with("wlcast "), "unexpected version output: {vout}");
}

#[test]
fn cli_unknown_flag_and_missing_profile_exit_cleanly() {
    let tmp = TempDirGuard(make_temp_dir("cli-err"));
    let cfg = tmp.0.join("config.toml");

    let bad_flag = Command::new(wlcast_bin())
        .arg("--definitely-not-a-flag")
        .output()
        .expect("run wlcast with unknown flag");
    assert!(!bad_flag.status.success(), "unknown flag must fail");
    let stderr = String::from_utf8_lossy(&bad_flag.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "unknown flag must not panic: {stderr}"
    );

    let missing_prof = Command::new(wlcast_bin())
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--profile",
            "does-not-exist",
        ])
        .output()
        .expect("run wlcast with missing profile");
    assert!(!missing_prof.status.success(), "missing profile must fail");
    let stderr2 = String::from_utf8_lossy(&missing_prof.stderr);
    assert!(
        !stderr2.contains("panicked at"),
        "missing profile must not panic: {stderr2}"
    );
}

#[test]
fn cli_save_profile_and_list_profiles_masks_token_and_sets_permissions() {
    let tmp = TempDirGuard(make_temp_dir("cli-profile"));
    let cfg = tmp.0.join("config.toml");

    // Pick a bound-and-dropped ephemeral port so the connection fails immediately AFTER saving the profile.
    let dead_addr = {
        let sock = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        sock.local_addr().unwrap()
    };

    let save_out = Command::new(wlcast_bin())
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--save-profile",
            "workstation",
            "--token",
            "super-secret-token-value",
            "--decoder",
            "openh264",
            "--software",
            &dead_addr.to_string(),
        ])
        .output()
        .expect("run wlcast --save-profile");
    // Connection to dead_addr fails cleanly without panicking, after persisting config.toml.
    assert!(!save_out.status.success());
    let save_err = String::from_utf8_lossy(&save_out.stderr);
    assert!(
        !save_err.contains("panicked at"),
        "connection failure must not panic: {save_err}"
    );
    assert!(cfg.exists(), "config.toml must be written before connecting");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config.toml must have 0600 permissions on Unix");
    }

    let list_out = Command::new(wlcast_bin())
        .args(["--config", cfg.to_str().unwrap(), "--list-profiles"])
        .output()
        .expect("run wlcast --list-profiles");
    assert!(
        list_out.status.success(),
        "expected --list-profiles exit 0, stderr={}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_stdout.contains("workstation"),
        "profile list missing 'workstation': {list_stdout}"
    );
    assert!(
        !list_stdout.contains("super-secret-token-value"),
        "profile list must mask secrets: {list_stdout}"
    );
}

#[cfg(target_os = "linux")]
mod linux_gui_e2e {
    use super::*;
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use openh264::encoder::{
        BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode,
        UsageType,
    };
    use openh264::formats::{RgbaSliceU8, YUVBuffer};
    use openh264::OpenH264API;
    use wlcast_proto::{
        build_epoch_sei_nalu, AtlasSlot, ChromaFormat, VideoCodec, WindowKind, WindowMeta, S2C,
    };
    use wlcast_transport::iroh_backend::{spawn_iroh_server, IrohRelayConfig, IrohServerConfig};
    use wlcast_transport::{ServerTransport, ServerTransportEvent};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, MapState, Window};
    use x11rb::rust_connection::RustConnection;

    struct ChildGuard(Option<Child>);
    impl ChildGuard {
        fn new(child: Child) -> Self {
            Self(Some(child))
        }
        fn take_stderr_string(&mut self) -> String {
            use std::io::Read;
            let mut s = String::new();
            if let Some(child) = self.0.as_mut() {
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_string(&mut s);
                }
            }
            s
        }
    }
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn spawn_xvfb() -> (String, ChildGuard) {
        let base = 150 + ((std::process::id() % 200) as u32);
        for offset in 0..80 {
            let disp_num = base + offset;
            let lock_path = format!("/tmp/.X{disp_num}-lock");
            let sock_path = format!("/tmp/.X11-unix/X{disp_num}");
            if Path::new(&lock_path).exists() || Path::new(&sock_path).exists() {
                continue;
            }
            let disp = format!(":{disp_num}");
            let child = Command::new("Xvfb")
                .args([
                    &disp,
                    "-screen",
                    "0",
                    "1280x800x24",
                    "-ac",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn Xvfb (install xvfb)");
            let mut guard = ChildGuard::new(child);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = guard.0.as_mut().unwrap().try_wait() {
                    break;
                }
                if RustConnection::connect(Some(&disp)).is_ok() {
                    return (disp, guard);
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            drop(guard);
        }
        panic!("could not find a free Xvfb display");
    }

    fn encode_solid_cyan_h264_idr(w: usize, h: usize, epoch: u32) -> Vec<u8> {
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(1_500_000))
            .max_frame_rate(FrameRate::from_hz(15.0))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Low)
            .intra_frame_period(IntraFramePeriod::from_num_frames(1))
            .skip_frames(false);
        let mut enc =
            Encoder::with_api_config(OpenH264API::from_source(), cfg).expect("openh264 encoder");
        let mut rgba = Vec::with_capacity(w * h * 4);
        for _ in 0..(w * h) {
            // Solid bright cyan: R=20, G=220, B=230, A=255
            rgba.extend_from_slice(&[20, 220, 230, 255]);
        }
        let mut yuv = YUVBuffer::new(w, h);
        yuv.read_rgb(RgbaSliceU8::new(&rgba, (w, h)));
        let bs = enc.encode(&yuv).expect("openh264 encode");
        let mut au = build_epoch_sei_nalu(epoch);
        au.extend_from_slice(&bs.to_vec());
        au
    }

    fn get_window_title(conn: &RustConnection, win: Window) -> Option<String> {
        let net_wm_name = conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let utf8_string = conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()?
            .reply()
            .ok()?
            .atom;
        if let Ok(cookie) = conn.get_property(false, win, net_wm_name, utf8_string, 0, 256) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    if let Ok(s) = String::from_utf8(reply.value) {
                        return Some(s);
                    }
                }
            }
        }
        if let Ok(cookie) =
            conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
        {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return Some(String::from_utf8_lossy(&reply.value).into_owned());
                }
            }
        }
        None
    }

    fn find_mapped_window_by_title(
        conn: &RustConnection,
        root: Window,
        expected: &str,
    ) -> Option<Window> {
        let tree = conn.query_tree(root).ok()?.reply().ok()?;
        for child in tree.children {
            if let Some(attrs) = conn
                .get_window_attributes(child)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                if attrs.map_state == MapState::VIEWABLE {
                    if get_window_title(conn, child).as_deref() == Some(expected) {
                        return Some(child);
                    }
                }
            }
            if let Some(found) = find_mapped_window_by_title(conn, child, expected) {
                return Some(found);
            }
        }
        None
    }

    /// Real desktop client GUI binary E2E under `Xvfb`:
    /// - Spawns an embedded `iroh` server streaming real OpenH264 solid-cyan frames
    /// - Launches the compiled `wlcast` binary (`--software --decoder openh264 --exit-when-empty`)
    /// - Verifies `wlcast` creates a real X11 OS window titled `"Wlcast GUI E2E"`
    /// - Reads back the rendered X11 window pixels via `get_image` to prove real H.264 decode + blit
    /// - Sends `WindowDestroy` and asserts `wlcast` exits cleanly with status 0
    #[test]
    fn e2e_gui_binary_connects_over_iroh_renders_window_and_exits_when_empty() {
        let (disp, _xvfb) = spawn_xvfb();

        let atlas_w = 384usize;
        let atlas_h = 256usize;
        let win_w = 320u16;
        let win_h = 240u16;
        let idr_au = Arc::new(encode_solid_cyan_h264_idr(atlas_w, atlas_h, 1));

        let stop = Arc::new(AtomicBool::new(false));
        let close_window = Arc::new(AtomicBool::new(false));
        let close_window_srv = close_window.clone();
        let au_srv = idr_au.clone();

        let server = spawn_iroh_server(
            IrohServerConfig {
                relay: IrohRelayConfig::Disabled,
                key_path: None,
                auth_token: Some("e2e-gui-secret".to_string()),
            },
            stop,
            move |mut transport| {
                transport.send_control(
                    &S2C::ServerHello {
                        session_id: 99,
                        video_codec: VideoCodec::H264,
                        chroma: ChromaFormat::Yuv420,
                        supports_audio: false,
                    },
                    false,
                );
                transport.send_control(
                    &S2C::WindowCreate(WindowMeta {
                        win_id: 1,
                        kind: WindowKind::Toplevel,
                        parent_id: None,
                        rel_x: 0,
                        rel_y: 0,
                        w: win_w,
                        h: win_h,
                        scale: 1.0,
                        title: "Wlcast GUI E2E".to_string(),
                        app_id: "org.wlcast.e2e".to_string(),
                        accept_focus: true,
                        input_region: None,
                        decorated: true,
                    }),
                    false,
                );
                transport.send_control(
                    &S2C::AtlasLayout {
                        epoch: 1,
                        atlas_w: atlas_w as u16,
                        atlas_h: atlas_h as u16,
                        slots: vec![AtlasSlot {
                            win_id: 1,
                            x: 0,
                            y: 0,
                            w: win_w,
                            h: win_h,
                        }],
                    },
                    false,
                );

                let mut sent_destroy = false;
                let mut last_frame = Instant::now() - Duration::from_secs(1);
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    if close_window_srv.load(Ordering::SeqCst) && !sent_destroy {
                        transport.send_control(&S2C::WindowDestroy { win_id: 1 }, false);
                        sent_destroy = true;
                    }
                    if !sent_destroy && last_frame.elapsed() >= Duration::from_millis(100) {
                        let _ = transport.send_video_au((*au_srv).clone());
                        last_frame = Instant::now();
                    }
                    for ev in transport.poll_events(Duration::from_millis(40)) {
                        match ev {
                            ServerTransportEvent::RequestKeyframe if !sent_destroy => {
                                let _ = transport.send_video_au((*au_srv).clone());
                            }
                            ServerTransportEvent::Disconnected => return,
                            _ => {}
                        }
                    }
                }
            },
        )
        .expect("spawn_iroh_server");

        let client_child = Command::new(wlcast_bin())
            .env("DISPLAY", &disp)
            .env("WINIT_UNIX_BACKEND", "x11")
            .env("RUST_LOG", "info")
            .args([
                "--software",
                "--decoder",
                "openh264",
                "--exit-when-empty",
                "--iroh-relay",
                "disabled",
                "--token",
                "e2e-gui-secret",
                &server.ticket,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wlcast GUI binary");
        let mut client_guard = ChildGuard::new(client_child);

        let (xconn, screen_num) =
            RustConnection::connect(Some(&disp)).expect("X11 observer connect");
        let root = xconn.setup().roots[screen_num].root;

        // 1) Wait for wlcast to map a real X11 window titled "Wlcast GUI E2E" and paint cyan pixels.
        let mut found_window = None;
        let mut verified_cyan_pixels = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !verified_cyan_pixels {
            if let Ok(Some(status)) = client_guard.0.as_mut().unwrap().try_wait() {
                let stderr = client_guard.take_stderr_string();
                panic!("wlcast exited prematurely with status {status}\n--- wlcast stderr ---\n{stderr}");
            }
            if found_window.is_none() {
                found_window = find_mapped_window_by_title(&xconn, root, "Wlcast GUI E2E");
            }
            if let Some(win) = found_window {
                if let Some(geom) = xconn.get_geometry(win).ok().and_then(|c| c.reply().ok()) {
                    if geom.width >= 64 && geom.height >= 64 {
                        let sample_x = (geom.width / 2).saturating_sub(16) as i16;
                        let sample_y = (geom.height / 2).saturating_sub(16) as i16;
                        if let Some(img) = xconn
                            .get_image(
                                ImageFormat::Z_PIXMAP,
                                win,
                                sample_x,
                                sample_y,
                                32,
                                32,
                                !0u32,
                            )
                            .ok()
                            .and_then(|c| c.reply().ok())
                        {
                            // 24-bit Xvfb ZPixmap is 4 bytes/pixel BGRX (little-endian).
                            let mut r_sum = 0u64;
                            let mut g_sum = 0u64;
                            let mut b_sum = 0u64;
                            let mut count = 0u64;
                            for px in img.data.chunks_exact(4) {
                                b_sum += px[0] as u64;
                                g_sum += px[1] as u64;
                                r_sum += px[2] as u64;
                                count += 1;
                            }
                            if count > 0 {
                                let r = (r_sum / count) as u8;
                                let g = (g_sum / count) as u8;
                                let b = (b_sum / count) as u8;
                                // Expect decoded cyan (R~20, G~220, B~230) with YUV tolerance.
                                if g > 150 && b > 150 && r < 100 {
                                    verified_cyan_pixels = true;
                                }
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }

        assert!(
            found_window.is_some(),
            "wlcast did not create a mapped X11 window titled 'Wlcast GUI E2E'"
        );
        assert!(
            verified_cyan_pixels,
            "wlcast X11 window pixels did not match decoded H.264 cyan frame"
        );

        // 2) Signal server to destroy the window; wlcast must exit 0 via --exit-when-empty.
        close_window.store(true, Ordering::SeqCst);

        let exit_deadline = Instant::now() + Duration::from_secs(10);
        let mut exit_status = None;
        while Instant::now() < exit_deadline {
            if let Ok(Some(st)) = client_guard.0.as_mut().unwrap().try_wait() {
                exit_status = Some(st);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status =
            exit_status.expect("wlcast did not exit after WindowDestroy with --exit-when-empty");
        assert!(
            status.success(),
            "expected wlcast clean exit 0 after WindowDestroy, got {status}"
        );

        server.stop();
    }

    fn spawn_headless_weston(runtime_dir: &Path) -> (String, ChildGuard) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(runtime_dir).expect("create XDG_RUNTIME_DIR");
        fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 XDG_RUNTIME_DIR");

        let sock = format!("wayland-wlcast-e2e-{}", std::process::id());
        let sock_path = runtime_dir.join(&sock);
        let _ = fs::remove_file(&sock_path);

        let child = Command::new("weston")
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args([
                "--backend=headless",
                &format!("--socket={sock}"),
                "--width=1280",
                "--height=800",
                "--idle-time=0",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn weston --backend=headless (install weston)");
        let mut guard = ChildGuard::new(child);

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Ok(Some(st)) = guard.0.as_mut().unwrap().try_wait() {
                let err = guard.take_stderr_string();
                panic!("weston exited prematurely with {st}\n--- weston stderr ---\n{err}");
            }
            if sock_path.exists() {
                return (sock, guard);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if let Some(child) = guard.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let err = guard.take_stderr_string();
        panic!("weston socket {} did not appear\n--- weston stderr ---\n{err}", sock_path.display());
    }

    /// Real desktop client GUI binary E2E under native Linux Wayland (`weston --backend=headless`):
    /// - Removes `DISPLAY` and sets `WINIT_UNIX_BACKEND=wayland` so X11 fallback is impossible
    /// - Spawns an embedded `iroh` server streaming real OpenH264 solid-cyan frames
    /// - Launches the compiled `wlcast` binary with `WAYLAND_DEBUG=client`
    /// - Asserts on the real Wayland wire protocol that `wlcast`:
    ///   1) creates an `xdg_toplevel` titled `"Wlcast Wayland E2E"`
    ///   2) attaches a `wl_shm` `wl_buffer` and commits the `wl_surface` (real frame presentation)
    /// - Sends `WindowDestroy` and asserts `wlcast` exits cleanly with status 0
    #[test]
    fn e2e_gui_binary_wayland_connects_over_iroh_renders_window_and_exits_when_empty() {
        use std::collections::VecDeque;
        use std::io::{BufRead, BufReader};
        use std::sync::Mutex;

        let runtime_guard = super::TempDirGuard(super::make_temp_dir("wayland-gui-e2e"));
        let (wl_sock, _weston) = spawn_headless_weston(&runtime_guard.0);

        let atlas_w = 384usize;
        let atlas_h = 256usize;
        let win_w = 320u16;
        let win_h = 240u16;
        let idr_au = Arc::new(encode_solid_cyan_h264_idr(atlas_w, atlas_h, 1));

        let stop = Arc::new(AtomicBool::new(false));
        let close_window = Arc::new(AtomicBool::new(false));
        let close_window_srv = close_window.clone();
        let au_srv = idr_au.clone();

        let server = spawn_iroh_server(
            IrohServerConfig {
                relay: IrohRelayConfig::Disabled,
                key_path: None,
                auth_token: Some("e2e-wayland-secret".to_string()),
            },
            stop,
            move |mut transport| {
                transport.send_control(
                    &S2C::ServerHello {
                        session_id: 100,
                        video_codec: VideoCodec::H264,
                        chroma: ChromaFormat::Yuv420,
                        supports_audio: false,
                    },
                    false,
                );
                transport.send_control(
                    &S2C::WindowCreate(WindowMeta {
                        win_id: 1,
                        kind: WindowKind::Toplevel,
                        parent_id: None,
                        rel_x: 0,
                        rel_y: 0,
                        w: win_w,
                        h: win_h,
                        scale: 1.0,
                        title: "Wlcast Wayland E2E".to_string(),
                        app_id: "org.wlcast.e2e.wayland".to_string(),
                        accept_focus: true,
                        input_region: None,
                        decorated: true,
                    }),
                    false,
                );
                transport.send_control(
                    &S2C::AtlasLayout {
                        epoch: 1,
                        atlas_w: atlas_w as u16,
                        atlas_h: atlas_h as u16,
                        slots: vec![AtlasSlot {
                            win_id: 1,
                            x: 0,
                            y: 0,
                            w: win_w,
                            h: win_h,
                        }],
                    },
                    false,
                );

                let mut sent_destroy = false;
                let mut last_frame = Instant::now() - Duration::from_secs(1);
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    if close_window_srv.load(Ordering::SeqCst) && !sent_destroy {
                        transport.send_control(&S2C::WindowDestroy { win_id: 1 }, false);
                        sent_destroy = true;
                    }
                    if !sent_destroy && last_frame.elapsed() >= Duration::from_millis(100) {
                        let _ = transport.send_video_au((*au_srv).clone());
                        last_frame = Instant::now();
                    }
                    for ev in transport.poll_events(Duration::from_millis(40)) {
                        match ev {
                            ServerTransportEvent::RequestKeyframe if !sent_destroy => {
                                let _ = transport.send_video_au((*au_srv).clone());
                            }
                            ServerTransportEvent::Disconnected => return,
                            _ => {}
                        }
                    }
                }
            },
        )
        .expect("spawn_iroh_server");

        let mut client_child = Command::new(wlcast_bin())
            .env_remove("DISPLAY")
            .env("XDG_RUNTIME_DIR", &runtime_guard.0)
            .env("WAYLAND_DISPLAY", &wl_sock)
            .env("WINIT_UNIX_BACKEND", "wayland")
            .env("WAYLAND_DEBUG", "client")
            .env("RUST_LOG", "info")
            .args([
                "--software",
                "--decoder",
                "openh264",
                "--exit-when-empty",
                "--iroh-relay",
                "disabled",
                "--token",
                "e2e-wayland-secret",
                &server.ticket,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wlcast Wayland GUI binary");

        let stderr = client_child.stderr.take().expect("client stderr piped");
        let mut client_guard = ChildGuard::new(client_child);

        let saw_title = Arc::new(AtomicBool::new(false));
        let saw_attach = Arc::new(AtomicBool::new(false));
        let saw_commit_after_attach = Arc::new(AtomicBool::new(false));
        let recent_logs = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(120)));

        let saw_title_t = saw_title.clone();
        let saw_attach_t = saw_attach.clone();
        let saw_commit_t = saw_commit_after_attach.clone();
        let recent_logs_t = recent_logs.clone();
        let log_reader = std::thread::spawn(move || {
            use std::collections::{HashMap, HashSet};
            let reader = BufReader::new(stderr);
            // Map xdg_surface@X -> wl_surface@S, and xdg_toplevel@T -> wl_surface@S,
            // so we only count attach+commit on the actual toplevel window surface
            // (never CSD decoration subsurfaces or cursor surfaces).
            let mut xdg_to_surface: HashMap<String, String> = HashMap::new();
            let mut toplevel_to_surface: HashMap<String, String> = HashMap::new();
            let mut target_surface: Option<String> = None;
            let mut attached_surfaces: HashSet<String> = HashSet::new();
            let mut committed_after_attach: HashSet<String> = HashSet::new();

            let extract_token = |s: &str, prefix: &str| -> Option<String> {
                let start = s.find(prefix)?;
                let rest = &s[start..];
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '@')
                    .unwrap_or(rest.len());
                Some(rest[..end].to_string())
            };

            for line in reader.lines().map_while(Result::ok) {
                if line.contains(".get_xdg_surface(") {
                    if let (Some(xdg_s), Some(wl_s)) = (
                        extract_token(&line, "xdg_surface@"),
                        extract_token(&line, "wl_surface@"),
                    ) {
                        xdg_to_surface.insert(xdg_s, wl_s);
                    }
                } else if line.contains(".get_toplevel(") {
                    if let (Some(xdg_s), Some(tl)) = (
                        extract_token(&line, "xdg_surface@"),
                        extract_token(&line, "xdg_toplevel@"),
                    ) {
                        if let Some(wl_s) = xdg_to_surface.get(&xdg_s) {
                            toplevel_to_surface.insert(tl, wl_s.clone());
                        }
                    }
                } else if line.contains("xdg_toplevel@")
                    && line.contains("set_title(\"Wlcast Wayland E2E\")")
                {
                    if let Some(tl) = extract_token(&line, "xdg_toplevel@") {
                        if let Some(wl_s) = toplevel_to_surface.get(&tl) {
                            target_surface = Some(wl_s.clone());
                            saw_title_t.store(true, Ordering::SeqCst);
                            if attached_surfaces.contains(wl_s) {
                                saw_attach_t.store(true, Ordering::SeqCst);
                            }
                            if committed_after_attach.contains(wl_s) {
                                saw_commit_t.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                } else if line.contains(".attach(wl_buffer@") {
                    if let Some(wl_s) = extract_token(&line, "wl_surface@") {
                        attached_surfaces.insert(wl_s.clone());
                        if target_surface.as_deref() == Some(wl_s.as_str()) {
                            saw_attach_t.store(true, Ordering::SeqCst);
                        }
                    }
                } else if line.contains(".commit()") {
                    if let Some(wl_s) = extract_token(&line, "wl_surface@") {
                        if attached_surfaces.contains(&wl_s) {
                            committed_after_attach.insert(wl_s.clone());
                            if target_surface.as_deref() == Some(wl_s.as_str()) {
                                saw_commit_t.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
                if let Ok(mut buf) = recent_logs_t.lock() {
                    if buf.len() >= 120 {
                        buf.pop_front();
                    }
                    buf.push_back(line);
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline
            && !(saw_title.load(Ordering::SeqCst)
                && saw_attach.load(Ordering::SeqCst)
                && saw_commit_after_attach.load(Ordering::SeqCst))
        {
            if let Ok(Some(status)) = client_guard.0.as_mut().unwrap().try_wait() {
                let _ = log_reader.join();
                let tail = recent_logs
                    .lock()
                    .map(|b| b.iter().cloned().collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default();
                panic!("wlcast Wayland client exited prematurely with status {status}\n--- stderr tail ---\n{tail}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let got_title = saw_title.load(Ordering::SeqCst);
        let got_attach = saw_attach.load(Ordering::SeqCst);
        let got_commit = saw_commit_after_attach.load(Ordering::SeqCst);
        if !(got_title && got_attach && got_commit) {
            let tail = recent_logs
                .lock()
                .map(|b| b.iter().cloned().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            panic!(
                "wlcast Wayland GUI E2E assertions failed (title={got_title}, attach={got_attach}, commit={got_commit})\n--- stderr tail ---\n{tail}"
            );
        }

        // Signal server to destroy the window; wlcast must exit 0 via --exit-when-empty.
        close_window.store(true, Ordering::SeqCst);

        let exit_deadline = Instant::now() + Duration::from_secs(10);
        let mut exit_status = None;
        while Instant::now() < exit_deadline {
            if let Ok(Some(st)) = client_guard.0.as_mut().unwrap().try_wait() {
                exit_status = Some(st);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = exit_status
            .expect("wlcast Wayland client did not exit after WindowDestroy with --exit-when-empty");
        assert!(
            status.success(),
            "expected wlcast Wayland client clean exit 0 after WindowDestroy, got {status}"
        );

        let _ = log_reader.join();
        server.stop();
    }
}
