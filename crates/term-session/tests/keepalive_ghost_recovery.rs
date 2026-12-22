#![allow(clippy::unwrap_used)]

//! Regression tests for ghost viewers (#456): a viewer that vanishes
//! without closing its socket (half-open forwarded connection after an
//! abrupt network drop, or a client main loop wedged outside muxio) must
//! be detected by transport keepalive, evicted by the gateway, and stop
//! pinning the shared session geometry to its stale viewport.
//!
//! The wedged viewer is simulated with a real IPC client carrying a
//! progress probe: while the test stamps the probe it behaves like a
//! healthy viewer (pongs flow, geometry stays pinned by its small
//! viewport); once stamping stops, pongs cease and the gateway watchdog
//! must tear the connection down and restore the survivor's geometry.
//!
//! The second test covers the half-open transport peer: the ghost
//! viewer sits behind a byte proxy that forwards in both directions
//! until told to freeze, after which it holds both sockets open but
//! reads and forwards nothing, while the session floods PTY output
//! into the buffers. The ghost client itself stays perfectly healthy
//! (it keeps stamping its probe); only the transport path is dead.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use muxio_tokio_mpsc_adapter::ChannelCallerExt;
use muxio_tokio_rpc_ipc_client::{
    KeepaliveConfig, ProgressProbe, RpcCallPrebuffered, RpcIpcClient, RpcServiceCallerInterface,
};
use term_session_muxio_service_definitions::{
    Attach, AttachRequest, ChannelInfo, ChannelName, ListChannels, SUBSCRIBE_OUTPUT_METHOD_ID,
    ShutdownGateway, Spawn, SpawnRequest,
};
use term_session_server::run_gateway_with_keepalive_config;
use term_test_support::{unique_gateway_name, wait_for_async};

/// Prod keepalive cadence is 5s/15s; tests use short but scheduler-tolerant
/// intervals (the same lesson as muxio's own keepalive tests: tight
/// millisecond configs turn routine CI scheduling jitter into false
/// timeouts).
const TEST_PING_INTERVAL: Duration = Duration::from_millis(100);
const TEST_IDLE_TIMEOUT: Duration = Duration::from_millis(1200);
/// How often the healthy phase stamps the ghost viewer's progress probe.
const MARK_INTERVAL: Duration = Duration::from_millis(50);
/// Healthy-phase hold: well past the would-be eviction time if stamping
/// did not keep the viewer alive (stale at TEST_IDLE_TIMEOUT, then one
/// more idle window of server silence).
const ALIVE_HOLD: Duration = Duration::from_secs(4);
/// Buffer size for one proxy pump read/write cycle.
const PROXY_BUF_BYTES: usize = 64 * 1024;
/// How often a frozen proxy pump re-checks its stop flag (it never reads
/// while frozen, so the poll cadence only bounds restart latency).
const PROXY_STOP_POLL: Duration = Duration::from_millis(25);
/// Flood volume that must reach the ghost before the proxy freezes:
/// proves PTY output was really streaming through the pump.
const STREAMED_MIN_BYTES: usize = 64 * 1024;

fn test_keepalive_config() -> KeepaliveConfig {
    KeepaliveConfig::new(TEST_PING_INTERVAL, TEST_IDLE_TIMEOUT)
}

/// RAII cleanup for socket-path artifacts (see gateway_bind_recovery):
/// declare before the gateway task so the task settles first on drop.
struct PathGuard(Option<PathBuf>);

impl PathGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self(path)
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(target_os = "linux")]
fn socket_path(_gateway: &str) -> Option<PathBuf> {
    None
}

#[cfg(not(target_os = "linux"))]
fn socket_path(gateway: &str) -> Option<PathBuf> {
    if cfg!(windows) {
        return Some(PathBuf::from(format!(r"\\.\pipe\{gateway}")));
    }
    Some(PathBuf::from("/tmp").join(gateway))
}

/// Poll-connect a plain IPC client (no progress probe: its runtime answers
/// pings unconditionally, like the short-lived admin clients).
async fn connect_plain(gateway: &str) -> Arc<RpcIpcClient> {
    let start = std::time::Instant::now();
    loop {
        match RpcIpcClient::new(gateway).await {
            Ok(c) => return c,
            Err(_) if start.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("gateway {gateway} not reachable after 20s: {e}"),
        }
    }
}

/// Poll-connect a viewer client whose pongs are gated on a progress probe
/// (the production `run_session` shape): healthy only while stamped.
async fn connect_wedged_viewer(gateway: &str) -> Arc<RpcIpcClient> {
    let config = test_keepalive_config().with_progress(ProgressProbe::new());
    let start = std::time::Instant::now();
    loop {
        match RpcIpcClient::new_with_keepalive_config(gateway, Some(config.clone())).await {
            Ok(c) => return c,
            Err(_) if start.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("gateway {gateway} not reachable after 20s: {e}"),
        }
    }
}

async fn attach(client: &RpcIpcClient, channel: &str, hostname: &str) -> usize {
    Attach::call(
        client,
        AttachRequest {
            channel: channel.to_string(),
            hostname: hostname.to_string(),
            pid: std::process::id() as u64,
            user: "test-user".to_string(),
            version: "test-version".to_string(),
            ssh_ip: None,
            ssh_port: None,
        },
    )
    .await
    .expect("attach")
}

async fn spawn_sleep(
    client: &RpcIpcClient,
    cmd: Option<Vec<String>>,
    cols: u16,
    rows: u16,
) -> (u16, u16) {
    let resp = Spawn::call(
        client,
        SpawnRequest {
            cmd,
            cols,
            rows,
            cwd: None,
        },
    )
    .await
    .expect("spawn");
    (resp.cols, resp.rows)
}

async fn channel_info(poller: &RpcIpcClient, channel: &str) -> Option<ChannelInfo> {
    let resp = ListChannels::call(poller, ()).await.ok()?;
    resp.channels.into_iter().find(|c| c.name == channel)
}

/// Poll until the ghost viewer is evicted and the session geometry is
/// back to the survivor's 120x40 viewport (the shared assertion of both
/// ghost scenarios).
async fn wait_evicted_and_recovered(
    poller: &Arc<RpcIpcClient>,
    channel: &str,
    survivor_conn: usize,
    ghost_conn: usize,
) -> ChannelInfo {
    wait_for_async(
        Duration::from_secs(20),
        "ghost never evicted or geometry never recovered",
        || {
            let poller = Arc::clone(poller);
            async move {
                let info = channel_info(&poller, channel).await?;
                let session = info.session.as_ref()?;
                let recovered = session.cols == 120
                    && session.rows == 40
                    && info.clients.len() == 1
                    && info.clients.iter().any(|c| c.conn_id == survivor_conn)
                    && info.clients.iter().all(|c| c.conn_id != ghost_conn);
                recovered.then_some(info)
            }
        },
    )
    .await
}

/// One direction of the half-open test proxy: copies bytes reader-to-
/// writer until `stop` is set, then holds both halves open without
/// reading (the kernel buffers absorb whatever arrives next, which is
/// exactly the backpressure a silently dropped peer creates).
async fn pump<R, W>(mut reader: R, mut writer: W, stop: Arc<AtomicBool>)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut buf = vec![0u8; PROXY_BUF_BYTES];
    loop {
        if stop.load(Ordering::Relaxed) {
            tokio::time::sleep(PROXY_STOP_POLL).await;
            continue;
        }
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[tokio::test]
async fn wedged_viewer_is_evicted_and_geometry_recovers() {
    let gw_str = unique_gateway_name("ghost-evict");
    let gw = ChannelName::parse(&gw_str).expect("parse gateway");
    let channel = "test/ghost_keepalive";
    let _path_guard = PathGuard::new(socket_path(&gw_str));

    let task = tokio::spawn(run_gateway_with_keepalive_config(
        gw.clone(),
        Some(test_keepalive_config()),
    ));

    // Survivor viewer: large viewport, plain runtime (pongs forever).
    let survivor = connect_plain(&gw_str).await;
    let survivor_conn = attach(&survivor, channel, "survivor").await;
    let mock = term_session_mock::get_mock_bin()
        .to_string_lossy()
        .to_string();
    spawn_sleep(
        &survivor,
        Some(vec![mock, "sleep".into(), "60000".into()]),
        120,
        40,
    )
    .await;

    // Ghost viewer: small viewport, probe-gated pongs.
    let ghost = connect_wedged_viewer(&gw_str).await;
    let ghost_conn = attach(&ghost, channel, "ghost").await;
    spawn_sleep(&ghost, None, 40, 10).await;

    // Healthy phase: stamp the probe (the production main loop does this
    // once per iteration). The ghost must stay registered and keep the
    // session pinned at its small geometry.
    let marking = Arc::new(AtomicBool::new(true));
    let marker = {
        let ghost = Arc::clone(&ghost);
        let marking = Arc::clone(&marking);
        tokio::spawn(async move {
            while marking.load(Ordering::Relaxed) {
                ghost.mark_progress();
                tokio::time::sleep(MARK_INTERVAL).await;
            }
        })
    };

    let pinned = wait_for_async(
        Duration::from_secs(10),
        "ghost never pinned geometry",
        || {
            let poller = Arc::clone(&survivor);
            async move {
                let info = channel_info(&poller, channel).await?;
                let session = info.session.as_ref()?;
                let pinned = session.cols == 40
                    && session.rows == 10
                    && info.clients.iter().any(|c| c.conn_id == ghost_conn);
                pinned.then_some(info)
            }
        },
    )
    .await;
    assert_eq!(
        pinned.clients.len(),
        2,
        "both viewers attached while healthy"
    );

    // Hold well past the idle window: a viewer that failed to pong would
    // already be evicted, so the ghost surviving proves stamping works.
    tokio::time::sleep(ALIVE_HOLD).await;
    let info = channel_info(&survivor, channel)
        .await
        .expect("channel listed while ghost healthy");
    assert!(
        info.clients.iter().any(|c| c.conn_id == ghost_conn),
        "stamped ghost must survive past the idle window, clients: {:?}",
        info.clients.iter().map(|c| c.conn_id).collect::<Vec<_>>()
    );

    // Wedge the viewer: its socket stays open and its runtime stays
    // alive, but pongs cease. The gateway watchdog must evict it and the
    // session geometry must return to the survivor's viewport.
    marking.store(false, Ordering::Relaxed);
    marker.abort();
    let _ = marker.await;

    let recovered = wait_evicted_and_recovered(&survivor, channel, survivor_conn, ghost_conn).await;
    assert_eq!(recovered.clients.len(), 1, "only the survivor remains");

    // The teardown is at the transport, not just the registry: the server
    // closed the socket, so the ghost observes a disconnect.
    wait_for_async(
        Duration::from_secs(10),
        "ghost client never observed transport disconnect",
        || {
            let ghost = Arc::clone(&ghost);
            async move { (!ghost.is_connected()).then_some(()) }
        },
    )
    .await;

    ShutdownGateway::call(&*survivor, true)
        .await
        .expect("shutdown");
    let code = task
        .await
        .expect("gateway task completes")
        .expect("clean exit");
    assert_eq!(code, 0);
}

/// Half-open peer under streaming backpressure: the ghost viewer client
/// stays alive and keeps stamping its progress probe, but a byte proxy
/// in front of it freezes (holds both sockets, reads and forwards
/// nothing) while the session floods PTY output. The gateway watchdog
/// must evict the ghost connection and restore the survivor's geometry
/// even though its writer blocks on the filled socket buffer.
///
/// Note: this needs a current `term-session-mock` binary (`flood`
/// mode). Workspace builds produce it fresh; a scoped
/// `cargo test -p term-session` against a stale target directory does
/// not rebuild dependency binaries, so run
/// `cargo build -p term-session-mock` first in that case.
#[tokio::test]
async fn half_open_proxy_ghost_is_evicted_under_streaming_backpressure() {
    use interprocess::local_socket::tokio::prelude::*;
    use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};

    let gw_str = unique_gateway_name("ghost-halfopen");
    let gw = ChannelName::parse(&gw_str).expect("parse gateway");
    let channel = "test/ghost_halfopen";
    let proxy_name = unique_gateway_name("ghost-proxy");
    let _path_guard = PathGuard::new(socket_path(&gw_str));
    let _proxy_guard = PathGuard::new(socket_path(&proxy_name));
    let task = tokio::spawn(run_gateway_with_keepalive_config(
        gw.clone(),
        Some(test_keepalive_config()),
    ));

    // Survivor viewer on a flooding session command (120x40).
    let survivor = connect_plain(&gw_str).await;
    let survivor_conn = attach(&survivor, channel, "survivor").await;
    let mock = term_session_mock::get_mock_bin()
        .to_string_lossy()
        .to_string();
    spawn_sleep(&survivor, Some(vec![mock, "flood".into()]), 120, 40).await;

    // One-shot proxy: bind the ghost-facing name, accept the ghost,
    // connect upstream to the real gateway, then pump both directions.
    let proxy_ns = proxy_name
        .as_str()
        .to_ns_name::<GenericNamespaced>()
        .expect("proxy ns name");
    let listener = ListenerOptions::new()
        .name(proxy_ns)
        .create_tokio()
        .expect("bind proxy");
    let stop = Arc::new(AtomicBool::new(false));
    let accept_task = {
        let stop = Arc::clone(&stop);
        let upstream = gw_str.clone();
        tokio::spawn(async move {
            let ghost_side = listener.accept().await.expect("proxy accept");
            let upstream_ns = upstream
                .as_str()
                .to_ns_name::<GenericNamespaced>()
                .expect("upstream ns name");
            let server_side = LocalSocketStream::connect(upstream_ns)
                .await
                .expect("proxy upstream connect");
            let (ghost_r, ghost_w) = tokio::io::split(ghost_side);
            let (up_r, up_w) = tokio::io::split(server_side);
            let down = tokio::spawn(pump(up_r, ghost_w, Arc::clone(&stop)));
            let up = tokio::spawn(pump(ghost_r, up_w, stop));
            (down, up)
        })
    };

    // Ghost viewer behind the proxy: perfectly healthy client (probe
    // stamped throughout); only its transport path can die.
    let ghost = connect_wedged_viewer(&proxy_name).await;
    let (down_pump, up_pump) = tokio::time::timeout(Duration::from_secs(20), accept_task)
        .await
        .expect("proxy accept timed out")
        .expect("proxy task panicked");
    let ghost_conn = attach(&ghost, channel, "ghost").await;
    spawn_sleep(&ghost, None, 40, 10).await;

    let marking = Arc::new(AtomicBool::new(true));
    let marker = {
        let ghost = Arc::clone(&ghost);
        let marking = Arc::clone(&marking);
        tokio::spawn(async move {
            while marking.load(Ordering::Relaxed) {
                ghost.mark_progress();
                tokio::time::sleep(MARK_INTERVAL).await;
            }
        })
    };

    // Subscribe the ghost to PTY output and drain it, proving the flood
    // really streams through the proxy before the freeze.
    let (_, mut reader) = ghost
        .open_channel(SUBSCRIBE_OUTPUT_METHOD_ID, 0)
        .await
        .expect("ghost output subscription");
    let drained = Arc::new(AtomicUsize::new(0));
    let drain_task = {
        let drained = Arc::clone(&drained);
        tokio::spawn(async move {
            while let Some(chunk) = reader.recv().await {
                if let Ok(data) = chunk {
                    drained.fetch_add(data.len(), Ordering::Relaxed);
                }
            }
        })
    };

    wait_for_async(
        Duration::from_secs(10),
        "ghost never pinned geometry under flood",
        || {
            let poller = Arc::clone(&survivor);
            async move {
                let info = channel_info(&poller, channel).await?;
                let session = info.session.as_ref()?;
                let pinned = session.cols == 40
                    && session.rows == 10
                    && !session.exited
                    && info.clients.iter().any(|c| c.conn_id == ghost_conn);
                pinned.then_some(())
            }
        },
    )
    .await;
    wait_for_async(
        Duration::from_secs(10),
        "flood output never streamed to ghost",
        || {
            let drained = Arc::clone(&drained);
            async move { (drained.load(Ordering::Relaxed) >= STREAMED_MIN_BYTES).then_some(()) }
        },
    )
    .await;

    // Freeze the proxy: both sockets stay open, nothing is read or
    // forwarded, flood output piles into the socket buffers.
    stop.store(true, Ordering::Relaxed);

    let recovered = wait_evicted_and_recovered(&survivor, channel, survivor_conn, ghost_conn).await;
    assert_eq!(recovered.clients.len(), 1, "only the survivor remains");

    // Cleanup: stop the marker, drain, and pumps, then shut the gateway
    // down through the survivor. The ghost socket/proxy halves are held
    // by the (now aborted) pumps and drop with the tasks.
    marking.store(false, Ordering::Relaxed);
    marker.abort();
    let _ = marker.await;
    drain_task.abort();
    let _ = drain_task.await;
    up_pump.abort();
    down_pump.abort();
    let _ = up_pump.await;
    let _ = down_pump.await;
    drop(ghost);

    ShutdownGateway::call(&*survivor, true)
        .await
        .expect("shutdown");
    let code = task
        .await
        .expect("gateway task completes")
        .expect("clean exit");
    assert_eq!(code, 0);
}
