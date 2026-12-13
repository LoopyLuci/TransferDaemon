// The daemon runs in the background: started from a shortcut or by the window it must not open a console window.
#![cfg_attr(windows, windows_subsystem = "windows")]
//! TransferDaemon daemon binary.
//!
//! Starts all seven gRPC services on `[::1]:50051` (override with `TRANSFERD_ADDR`),
//! a peer transport listener on `addr+1`, and the background transport tick that
//! flushes queued messages over active lanes.

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Warnings and errors to stderr; RUST_LOG for more (e.g. RUST_LOG=transferd_overlay=debug).
    // The activity log takes every warning and error from every crate, and the daemon's own debug and info, whatever
    // RUST_LOG says: it is the record the windows show, and the one to read when something went wrong.
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    use tracing_subscriber::Layer as _;
    let console_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(console_filter),
        )
        .with(transferd_activity::ActivityLayer)
        .try_init();
    transferd_activity::install_panic_hook();
    if let Err(e) = transferd_activity::open(&transferd_control::client::data_dir()) {
        tracing::warn!("[activity] could not keep the activity log in its folder: {e}");
    }
    transferd_activity::record(
        transferd_activity::Level::Info,
        "system",
        "daemon",
        format!("daemon {} starting", env!("CARGO_PKG_VERSION")),
        &[],
    );
    // Under the manual policy (the default) this makes no request on its own; see update.rs.
    transferd_lib::update::start_background();
    let raw = std::env::var("TRANSFERD_ADDR").unwrap_or_else(|_| "127.0.0.1:50051".into());
    // Strip any scheme prefix (http:// or https://) — tonic serve() needs a bare SocketAddr.
    let addr_str = raw
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let addr: std::net::SocketAddr = addr_str.parse()?;

    // Use the platform-default encrypted store so data persists across restarts.
    let state = transferd_lib::new_state_persistent();

    // Generate a per-install gRPC auth token and persist it for UIs/launcher.
    // Loopback-only binding limits exposure, but local processes should not be
    // able to inject messages into the daemon.
    let grpc_token = {
        use rand::RngCore as _;
        let mut token_bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut token_bytes);
        let token = hex::encode(token_bytes);
        {
            let mut s = state.lock();
            s.auth_token = Some(token.clone());
        }
        let token_path = transferd_api::auth::token_file_path();
        if let Err(e) = transferd_api::auth::write_token_file(&token_path, &token) {
            tracing::warn!("[auth] could not persist token file: {e}");
        } else {
            println!("TransferDaemon auth token: {token_path:?}");
        }
        token
    };

    // The control hub: every operation over local HTTP and MCP, and the place the GUI and TUI attach so they can be
    // driven from outside (transferd-cli, ABP, any MCP client). TRANSFERD_CONTROL=off leaves it out.
    let control_facts = std::sync::Arc::new(std::sync::Mutex::new(serde_json::Map::new()));
    let hub = if std::env::var("TRANSFERD_CONTROL")
        .map(|v| v == "off" || v == "0")
        .unwrap_or(false)
    {
        None
    } else {
        let bind: std::net::SocketAddr = std::env::var("TRANSFERD_CONTROL_ADDR")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 50060)));
        let host = if addr.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            addr.ip().to_string()
        };
        let hub = transferd_control::hub::Hub::new(transferd_control::hub::HubConfig {
            grpc_url: format!("http://{host}:{}", addr.port()),
            grpc_token: Some(grpc_token.clone()),
            bind,
            version: env!("CARGO_PKG_VERSION").to_string(),
            facts: control_facts.clone(),
        });
        match transferd_control::hub::serve(hub.clone()).await {
            Ok(bound) => {
                println!("TransferDaemon control hub on http://{bound} (operations, MCP at /mcp)");
                Some(hub)
            }
            Err(e) => {
                tracing::error!("[control] could not start the control hub on {bind}: {e}");
                None
            }
        }
    };

    // Settings from config.json, applied while the daemon runs, and the snapshots of the encrypted
    // store they schedule. Taking and listing snapshots, and reading the settings in effect, go on
    // the hub as operations.
    let data_dir = transferd_control::client::data_dir();
    match transferd_store::default_store_path() {
        Ok(store) => {
            let root = transferd_lib::runtime_config::snapshot_root(&data_dir);
            let settings = transferd_lib::runtime_config::spawn_watcher(data_dir.clone());
            transferd_lib::runtime_config::spawn_snapshots(
                store.clone(),
                root.clone(),
                settings.clone(),
            );
            if let Some(hub) = &hub {
                let config_file = data_dir.join(transferd_lib::runtime_config::FILE_NAME);
                let ops = transferd_lib::snapshot_ops::Ops::new(store, root, config_file, settings);
                transferd_lib::snapshot_ops::register(hub, ops);
            }
        }
        Err(e) => tracing::warn!("[snapshots] no store path ({e}); snapshots are off"),
    }

    // The overlay: paired devices reach each other's services with no inbound port anywhere
    // (TRANSFERD_OVERLAY=off leaves it out). Its operations live on the control hub.
    // On a runtime worker: the node's post-quantum key derivation needs more stack than the main
    // thread has on Windows (1 MB).
    let _overlay = match hub.clone() {
        Some(hub) => tokio::spawn(async move { transferd_lib::overlay::start(&hub).await })
            .await
            .ok()
            .flatten(),
        None => None,
    };

    // Email and SMS: a client for a Mailstack server on a paired node, reached over the overlay. Off until the user
    // turns it on in the window (Mail, Settings); its operations are on the control hub as `mail.*`.
    let _mail = hub
        .as_ref()
        .map(|hub| transferd_lib::mailsms::start(hub, _overlay.clone()));

    // Start the telemetry collector and wire the global ATE hook.
    let telemetry_dir = transferd_control::client::data_dir().join("telemetry");
    std::fs::create_dir_all(&telemetry_dir)?;

    let collector = transferd_telemetry::TelemetryCollector::start(&telemetry_dir);
    {
        let mut s = state.lock();
        s.telemetry = Some(std::sync::Arc::clone(&collector));
    }

    // Register the global ATE lane-selection hook so session.rs emits events.
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        let col = std::sync::Arc::clone(&collector);
        transferd_core::telemetry::register_ate_hook(move |data| {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let mut hash = [0u8; 8];
            hash.copy_from_slice(&data.session_id[..8]);
            let event =
                transferd_telemetry::TelemetryEvent::AteLane(transferd_telemetry::AteLaneEvent {
                    ts,
                    session_id_hash: hash,
                    gsn: data.gsn,
                    selected_lane: data.selected_lane,
                    rtt_ms: data.rtt_ms,
                    bandwidth_bps: data.bandwidth_bps,
                    active_chunks: data.active_chunks,
                    total_lanes: data.total_lanes,
                });
            let col2 = std::sync::Arc::clone(&col);
            tokio::spawn(async move {
                col2.record(event).await;
            });
        });
    }

    // Background transport tick: flush queued messages over active lanes and
    // apply any inbound events (acks, read receipts, unsolicited messages).
    transferd_lib::transport::spawn_transport_tick(state.clone());

    // Start the inbound peer transport listener. By default it binds localhost
    // only (security); set TRANSFERD_BIND_ADDR=0.0.0.0 (or a LAN/Tailscale IP)
    // to accept direct peer connections so tailnet/LAN peers can connect
    // without a relay. The bound address is published as a direct `tcp://`
    // endpoint.
    {
        let state_clone = state.clone();
        let facts = control_facts.clone();
        let tcp_port = addr.port() + 1;
        let bind_host = std::env::var("TRANSFERD_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1".into());
        // A bad TRANSFERD_BIND_ADDR must not stop the daemon: it keeps running (and can still be driven and reached
        // by relay) with the peer listener off, and says so in the log.
        match format!("{bind_host}:{tcp_port}").parse::<std::net::SocketAddr>() {
            Err(e) => tracing::error!(
                "[transport] invalid peer bind address {bind_host:?}: {e}; direct peers are off"
            ),
            Ok(bind_addr) => spawn_peer_listener(state_clone, facts, bind_addr, bind_host),
        }
    }

    fn spawn_peer_listener(
        state_clone: std::sync::Arc<parking_lot::Mutex<transferd_lib::DaemonState>>,
        facts: std::sync::Arc<std::sync::Mutex<serde_json::Map<String, serde_json::Value>>>,
        bind_addr: std::net::SocketAddr,
        bind_host: String,
    ) {
        tokio::spawn(async move {
            match transferd_lib::transport::spawn_inbound_listener(state_clone.clone(), bind_addr)
                .await
            {
                Ok(listening) => {
                    println!("TransferDaemon peer listener on {listening} (bind {bind_host})");
                    state_clone.lock().peer_listen = Some(listening);
                    if let Ok(mut f) = facts.lock() {
                        f.insert(
                            "peer_listener".into(),
                            serde_json::json!(listening.to_string()),
                        );
                        f.insert("peer_bind".into(), serde_json::json!(bind_host));
                    }
                }
                Err(e) => {
                    tracing::error!("[transport] failed to bind peer listener: {e}");
                }
            }
        });
    }

    // Start the inbound relay listener if a relay is configured.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            transferd_lib::relay_hub::spawn_inbound_relay_listener(state_clone).await;
        });
    }

    // Initialize mesh networking (zero-relay direct mode + auto-meshing relay)
    {
        use parking_lot::Mutex as PkMutex;
        use std::sync::Arc as SyncArc;

        let config = transferd_lib::mesh::MeshConfig {
            enable_direct: true,
            enable_relay: true,
            mesh_maintenance_secs: 60,
            ..Default::default()
        };
        let mesh = SyncArc::new(PkMutex::new(transferd_lib::mesh::MeshNetwork::new(config)));

        // Register existing contacts in the mesh
        {
            let s = state.lock();
            for contact in &s.contacts {
                let mut m = mesh.lock();
                m.register_peer(&contact.id);
                if let Some(addr) = &contact.address {
                    m.set_direct_addr(&contact.id, addr);
                }
            }
        }

        // Start mesh maintenance loop
        let mesh_clone = mesh.clone();
        tokio::spawn(async move {
            transferd_lib::mesh::run_mesh_loop(mesh_clone).await;
        });
    }

    println!("TransferDaemon gRPC server listening on {addr}");

    let server = transferd_lib::grpc::add_all_services(tonic::transport::Server::builder(), state)
        .serve(addr);
    match &hub {
        Some(hub) => {
            let stop = hub.stop.clone();
            tokio::select! {
                r = server => r?,
                _ = stop.notified() => println!("TransferDaemon stopping (asked through the control hub)"),
                _ = tokio::signal::ctrl_c() => println!("TransferDaemon stopping"),
            }
            hub.shutdown();
        }
        None => server.await?,
    }

    Ok(())
}
