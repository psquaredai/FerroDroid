use anyhow::{Context, Result};
use ferrodroid_core::{
    DaemonRequest, DaemonResponse, DiagnosticReport, EmulatorBackend, FerroPaths,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::access::AccessPolicy;
use crate::container::LinuxContainerBackend;
use crate::{socket, validate};

/// Largest accepted request line in bytes, without the newline.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Concurrent client connections served at once.
pub const MAX_CONNECTIONS: usize = 32;
/// A connection that sends nothing for this long is closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Time allowed for writing a rejection before the connection is dropped.
const REJECT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Limits applied to every client connection.
#[derive(Debug, Clone, Copy)]
pub struct ServerLimits {
    pub max_request_bytes: usize,
    pub max_connections: usize,
    pub idle_timeout: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_request_bytes: MAX_REQUEST_BYTES,
            max_connections: MAX_CONNECTIONS,
            idle_timeout: IDLE_TIMEOUT,
        }
    }
}

struct ServerContext {
    backend: LinuxContainerBackend,
    policy: AccessPolicy,
    limits: ServerLimits,
    slots: Arc<Semaphore>,
}

pub async fn run_rpc_server(
    mut bound: socket::BoundSocket,
    paths: FerroPaths,
    policy: AccessPolicy,
) -> Result<()> {
    let std_listener = bound.take_listener()?;
    std_listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(std_listener)?;

    let limits = ServerLimits::default();
    let records = crate::recovery::RecordStore::new(&paths.runtime_dir);
    let backend = LinuxContainerBackend::new(paths);
    // Guests of an earlier run are never adopted or killed; operations on them are refused
    // with a recovery procedure until nothing of them remains.
    backend.report_leftovers();
    let ctx = Arc::new(ServerContext {
        backend,
        policy,
        limits,
        slots: Arc::new(Semaphore::new(limits.max_connections)),
    });
    info!(
        socket = %bound.path().display(),
        client_uid = policy.client_uid(),
        access_source = %policy.source(),
        "ferrodroidd listening for RPC connections (root and client UID only)"
    );

    let result = tokio::select! {
        result = serve(listener, Arc::clone(&ctx)) => result,
        result = shutdown_signal() => {
            info!("shutdown signal received, closing daemon socket");
            result
        }
    };
    if result.is_ok()
        && Arc::try_unwrap(ctx).is_ok()
        && let Err(err) = records.remove_empty_dir()
    {
        warn!(%err, "could not remove empty lifecycle directory");
    }
    drop(bound);
    result
}

async fn shutdown_signal() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).context("cannot watch SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("cannot watch SIGINT")?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
}

async fn serve(listener: UnixListener, ctx: Arc<ServerContext>) -> Result<()> {
    loop {
        let (stream, _addr) = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                // Transient errors such as EMFILE must not stop the daemon.
                warn!(%err, "failed to accept RPC connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            if let Err(err) = handle_connection(stream, ctx).await {
                warn!(%err, "client connection terminated with error");
            }
        });
    }
}

/// Checks peer credentials and the connection limit, then serves requests.
async fn handle_connection(stream: UnixStream, ctx: Arc<ServerContext>) -> Result<()> {
    let cred = stream.peer_cred().context("cannot read peer credentials")?;
    let peer_uid = cred.uid();
    if !ctx.policy.permits(peer_uid) {
        warn!(
            peer_uid,
            peer_pid = cred.pid(),
            client_uid = ctx.policy.client_uid(),
            "rejected RPC connection from unauthorised user"
        );
        reject(
            stream,
            format!(
                "permission denied: UID {peer_uid} may not control ferrodroidd (allowed: root and UID {})",
                ctx.policy.client_uid()
            ),
        )
        .await;
        return Ok(());
    }

    let Ok(_permit) = Arc::clone(&ctx.slots).try_acquire_owned() else {
        warn!(
            peer_uid,
            "rejected RPC connection: too many open connections"
        );
        reject(
            stream,
            "ferrodroidd is busy: too many open connections".into(),
        )
        .await;
        return Ok(());
    };

    let (reader, writer) = stream.into_split();
    serve_requests(BufReader::new(reader), writer, peer_uid, &ctx).await
}

/// Sends one error response without reading anything from the peer.
async fn reject(mut stream: UnixStream, message: String) {
    let response = DaemonResponse::Error { message };
    let _ = tokio::time::timeout(REJECT_WRITE_TIMEOUT, async {
        write_response(&mut stream, &response).await?;
        stream.shutdown().await
    })
    .await;
}

async fn serve_requests<R, W>(
    mut reader: R,
    mut writer: W,
    peer_uid: u32,
    ctx: &ServerContext,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let line = match tokio::time::timeout(
            ctx.limits.idle_timeout,
            read_bounded_line(&mut reader, ctx.limits.max_request_bytes),
        )
        .await
        {
            Err(_) => return Ok(()),
            Ok(result) => result?,
        };
        let line = match line {
            LineRead::Eof => return Ok(()),
            LineRead::TooLong => {
                let response = DaemonResponse::Error {
                    message: format!(
                        "request exceeds {} bytes; closing connection",
                        ctx.limits.max_request_bytes
                    ),
                };
                write_response(&mut writer, &response).await?;
                return Ok(());
            }
            LineRead::Line(line) => line,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let response = match parse_request(&line, peer_uid) {
            Ok(req) => dispatch(req, &ctx.backend, peer_uid).await,
            Err(message) => DaemonResponse::Error { message },
        };
        write_response(&mut writer, &response).await?;
    }
}

/// Parses and validates one request line.
fn parse_request(line: &[u8], peer_uid: u32) -> Result<DaemonRequest, String> {
    let req = serde_json::from_slice::<DaemonRequest>(line)
        .map_err(|err| format!("invalid RPC request JSON: {err}"))?;
    validate::validate_request(req, peer_uid).map_err(|err| format!("rejected request: {err}"))
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &DaemonResponse,
) -> std::io::Result<()> {
    let mut payload = serde_json::to_vec(response).map_err(std::io::Error::other)?;
    payload.push(b'\n');
    writer.write_all(&payload).await?;
    writer.flush().await
}

#[derive(Debug, PartialEq, Eq)]
enum LineRead {
    Line(Vec<u8>),
    Eof,
    TooLong,
}

/// Reads one `\n`-terminated line of at most `max` bytes without buffering more than that.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<LineRead> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line(line)
            });
        }
        if let Some(pos) = available.iter().position(|b| *b == b'\n') {
            if line.len() + pos > max {
                return Ok(LineRead::TooLong);
            }
            line.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(LineRead::Line(line));
        }
        let len = available.len();
        if line.len() + len > max {
            return Ok(LineRead::TooLong);
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn dispatch(
    req: DaemonRequest,
    backend: &LinuxContainerBackend,
    peer_uid: u32,
) -> DaemonResponse {
    match req {
        DaemonRequest::Ping => DaemonResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            euid: nix::unistd::geteuid().as_raw(),
        },
        DaemonRequest::Doctor => DaemonResponse::Doctor {
            report: DiagnosticReport::collect(),
        },
        DaemonRequest::DiskUsage { layer } => {
            // Directory walks must never block status or guest control RPCs.
            static SCAN: Semaphore = Semaphore::const_new(1);
            let Ok(permit) = SCAN.try_acquire() else {
                return DaemonResponse::Error {
                    message: "Disk scan busy".into(),
                };
            };
            let paths = backend.data_paths().clone();
            match tokio::task::spawn_blocking(move || {
                let _permit = permit;
                ferrodroid_core::storage::measure(&paths, &layer)
            })
            .await
            {
                Ok(Ok(usage)) => DaemonResponse::DiskUsage {
                    bytes: usage.bytes,
                    device: usage.device,
                    inode: usage.inode,
                },
                _ => DaemonResponse::Error {
                    message: "Disk usage unavailable".into(),
                },
            }
        }
        DaemonRequest::ListInstances => match backend.list_statuses().await {
            Ok(instances) => DaemonResponse::InstanceList { instances },
            Err(err) => DaemonResponse::Error {
                message: format!("{err:#}"),
            },
        },
        DaemonRequest::StartInstance {
            config,
            wayland_socket,
        } => match backend
            .start_for_peer(&config, wayland_socket.as_deref(), peer_uid)
            .await
        {
            Ok(instance) => DaemonResponse::InstanceStatus { instance },
            Err(err) => {
                error!(%err, instance = %config.id, "failed to start instance");
                DaemonResponse::Error {
                    message: format!("{err:#}"),
                }
            }
        },
        DaemonRequest::StopInstance { instance_id, force } => {
            match backend.stop(&instance_id, force).await {
                Ok(()) => DaemonResponse::Ok {
                    message: format!("instance `{instance_id}` stopped"),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            }
        }
        DaemonRequest::FreezeInstance { instance_id } => match backend.freeze(&instance_id).await {
            Ok(()) => DaemonResponse::Ok {
                message: format!("instance `{instance_id}` frozen"),
            },
            Err(err) => DaemonResponse::Error {
                message: format!("{err:#}"),
            },
        },
        DaemonRequest::ThawInstance { instance_id } => match backend.thaw(&instance_id).await {
            Ok(()) => DaemonResponse::Ok {
                message: format!("instance `{instance_id}` thawed"),
            },
            Err(err) => DaemonResponse::Error {
                message: format!("{err:#}"),
            },
        },
        DaemonRequest::GetStatus { instance_id } => match backend.status(&instance_id).await {
            Ok(instance) => DaemonResponse::InstanceStatus { instance },
            Err(err) => DaemonResponse::Error {
                message: format!("{err:#}"),
            },
        },
        DaemonRequest::Exec { instance_id, args } => {
            match backend.exec_in_instance(&instance_id, &args).await {
                Ok((exit_code, stdout, stderr)) => DaemonResponse::ExecOutput {
                    exit_code,
                    stdout,
                    stderr,
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AccessSource;
    use crate::socket::tests::TestDir;
    use tokio::io::AsyncReadExt;

    fn uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    struct TestServer {
        _dir: TestDir,
        socket: std::path::PathBuf,
        _bound: socket::BoundSocket,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn start_server(policy: AccessPolicy, limits: ServerLimits) -> TestServer {
        let dir = TestDir::new("srv");
        let paths = FerroPaths::from_root(dir.0.join("data"), dir.0.join("run"));
        let socket_path = dir.0.join("run/d.sock");
        let mut bound = socket::bind_daemon_socket(&socket_path, uid(), policy.client_uid())
            .expect("bind test socket");
        let std_listener = bound.take_listener().unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let listener = UnixListener::from_std(std_listener).unwrap();
        let ctx = Arc::new(ServerContext {
            backend: LinuxContainerBackend::new(paths),
            policy,
            limits,
            slots: Arc::new(Semaphore::new(limits.max_connections)),
        });
        let task = tokio::spawn(serve(listener, ctx));
        TestServer {
            socket: bound.path().to_path_buf(),
            _dir: dir,
            _bound: bound,
            task,
        }
    }

    async fn roundtrip(stream: &mut UnixStream, raw: &[u8]) -> DaemonResponse {
        stream.write_all(raw).await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            let n = stream.read(&mut byte).await.unwrap();
            if n == 0 || byte[0] == b'\n' {
                break;
            }
            buf.push(byte[0]);
        }
        serde_json::from_slice(&buf).expect("valid response JSON")
    }

    fn line(req: &DaemonRequest) -> Vec<u8> {
        let mut raw = serde_json::to_vec(req).unwrap();
        raw.push(b'\n');
        raw
    }

    fn error_text(response: DaemonResponse) -> String {
        match response {
            DaemonResponse::Error { message } => message,
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn measures_named_layers_only_and_rejects_traversal() {
        use ferrodroid_core::protocol::DiskLayer;
        use std::{fs, os::unix::fs::MetadataExt};
        let server = start_server(
            AccessPolicy::new(uid(), AccessSource::OwnUid),
            ServerLimits::default(),
        );
        let mut stream = UnixStream::connect(&server.socket).await.unwrap();
        let paths = FerroPaths::from_root(server._dir.0.join("data"), server._dir.0.join("run"));
        for (layer, dir) in [
            (
                DiskLayer::Instance("guest".into()),
                paths.instance_dir("guest"),
            ),
            (
                DiskLayer::Template("base".into()),
                paths.template_data_base("base"),
            ),
        ] {
            fs::create_dir_all(&dir).unwrap();
            let file = dir.join("test");
            fs::write(&file, vec![7; 16384]).unwrap();
            let meta = dir.metadata().unwrap();
            let expected = 512 * (meta.blocks() + file.metadata().unwrap().blocks());
            let req = line(&DaemonRequest::DiskUsage { layer });
            let reply = roundtrip(&mut stream, &req).await;
            assert!(
                matches!(reply, DaemonResponse::DiskUsage { bytes, device, inode }
                if (bytes, device, inode) == (expected, meta.dev(), meta.ino()))
            );
        }
        for layer in [
            DiskLayer::Instance("../x".into()),
            DiskLayer::Template("..".into()),
        ] {
            let req = line(&DaemonRequest::DiskUsage { layer });
            assert!(error_text(roundtrip(&mut stream, &req).await).contains("rejected request"));
        }
    }

    #[tokio::test]
    async fn serves_valid_and_rejects_invalid_requests() {
        let server = start_server(
            AccessPolicy::new(uid(), AccessSource::OwnUid),
            ServerLimits::default(),
        );
        let mut stream = UnixStream::connect(&server.socket).await.unwrap();

        match roundtrip(&mut stream, &line(&DaemonRequest::Ping)).await {
            DaemonResponse::Pong { euid, .. } => assert_eq!(euid, uid()),
            other => panic!("unexpected {other:?}"),
        }
        let req = serde_json::to_string(&DaemonRequest::ListInstances).unwrap() + "\n";
        match roundtrip(&mut stream, req.as_bytes()).await {
            DaemonResponse::InstanceList { instances } => assert!(instances.is_empty()),
            other => panic!("unexpected {other:?}"),
        }

        let msg = error_text(roundtrip(&mut stream, b"{not json}\n").await);
        assert!(msg.contains("invalid RPC request JSON"), "{msg}");

        let bad = serde_json::to_string(&DaemonRequest::GetStatus {
            instance_id: "../../etc".into(),
        })
        .unwrap()
            + "\n";
        let msg = error_text(roundtrip(&mut stream, bad.as_bytes()).await);
        assert!(msg.contains("invalid instance id"), "{msg}");

        // The connection stays usable after rejected requests.
        let req = serde_json::to_string(&DaemonRequest::GetStatus {
            instance_id: "game-1".into(),
        })
        .unwrap()
            + "\n";
        let msg = error_text(roundtrip(&mut stream, req.as_bytes()).await);
        assert!(msg.contains("not active"), "{msg}");
    }

    #[tokio::test]
    async fn leftover_guest_recovery_errors_reach_the_client() {
        use crate::container::ProcIdentity;
        use crate::recovery::{OwnershipRecord, RecordStore};
        use ferrodroid_core::{DevicePreset, InstanceConfig, InstanceState};

        let server = start_server(
            AccessPolicy::new(uid(), AccessSource::OwnUid),
            ServerLimits::default(),
        );
        // Restart state fixture: an earlier daemon run recorded a guest whose init is this
        // test process. It is alive, so the new daemon must neither adopt nor signal it.
        let id = "recovery-fixture-guest";
        let me = ProcIdentity::capture(std::path::Path::new("/proc"), std::process::id())
            .expect("own process identity");
        let config = InstanceConfig::new(id, "test-image", 7, DevicePreset::default());
        let run_dir = server.socket.parent().unwrap();
        RecordStore::new(run_dir)
            .write(&OwnershipRecord::new("earlier-run", &config, Some(me)))
            .unwrap();

        let mut stream = UnixStream::connect(&server.socket).await.unwrap();
        match roundtrip(&mut stream, &line(&DaemonRequest::ListInstances)).await {
            DaemonResponse::InstanceList { instances } => {
                assert_eq!(instances.len(), 1);
                assert_eq!(instances[0].id, id);
                assert_eq!(instances[0].state, InstanceState::Failed);
                assert_eq!(instances[0].metrics.pid, Some(me.pid));
            }
            other => panic!("unexpected {other:?}"),
        }

        let stop = DaemonRequest::StopInstance {
            instance_id: id.into(),
            force: true,
        };
        let msg = error_text(roundtrip(&mut stream, &line(&stop)).await);
        for expected in [
            "cannot stop: instance `recovery-fixture-guest`",
            "cannot prove it owns it",
            "its Android init is still running",
            "network slot 7 stays reserved",
            "reboot the computer",
        ] {
            assert!(msg.contains(expected), "missing {expected:?} in {msg}");
        }
        assert!(!msg.contains(&me.pid.to_string()), "no stale PIDs: {msg}");
        assert!(!msg.contains("sudo"), "no commands: {msg}");

        let exec = DaemonRequest::Exec {
            instance_id: id.into(),
            args: vec!["getprop".into()],
        };
        let msg = error_text(roundtrip(&mut stream, &line(&exec)).await);
        assert!(msg.contains("cannot run a command"), "{msg}");
        let freeze = DaemonRequest::FreezeInstance {
            instance_id: id.into(),
        };
        let msg = error_text(roundtrip(&mut stream, &line(&freeze)).await);
        assert!(msg.contains("cannot freeze"), "{msg}");
        assert!(
            run_dir
                .join("lifecycle")
                .join(format!("{id}.json"))
                .exists()
        );
    }

    #[tokio::test]
    async fn rejects_oversized_request_and_closes() {
        let limits = ServerLimits {
            max_request_bytes: 64,
            ..ServerLimits::default()
        };
        let server = start_server(AccessPolicy::new(uid(), AccessSource::OwnUid), limits);
        let mut stream = UnixStream::connect(&server.socket).await.unwrap();
        let mut big = vec![b'x'; 1000];
        big.push(b'\n');
        let msg = error_text(roundtrip(&mut stream, &big).await);
        assert!(msg.contains("exceeds 64 bytes"), "{msg}");
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "connection is closed after the error");
    }

    #[tokio::test]
    async fn rejects_unauthorised_peer_before_reading() {
        if uid() == 0 {
            // Root is always permitted; this check needs an unprivileged test user.
            return;
        }
        let server = start_server(
            AccessPolicy::new(uid() + 1, AccessSource::Explicit),
            ServerLimits::default(),
        );
        let mut stream = UnixStream::connect(&server.socket).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let response: DaemonResponse = serde_json::from_str(response.trim()).unwrap();
        let msg = error_text(response);
        assert!(msg.contains("permission denied"), "{msg}");
    }

    #[tokio::test]
    async fn rejects_connections_over_the_limit() {
        let limits = ServerLimits {
            max_connections: 1,
            ..ServerLimits::default()
        };
        let server = start_server(AccessPolicy::new(uid(), AccessSource::OwnUid), limits);
        let mut first = UnixStream::connect(&server.socket).await.unwrap();
        assert!(matches!(
            roundtrip(&mut first, &line(&DaemonRequest::Ping)).await,
            DaemonResponse::Pong { .. }
        ));
        let mut second = UnixStream::connect(&server.socket).await.unwrap();
        let mut response = String::new();
        second.read_to_string(&mut response).await.unwrap();
        let msg = error_text(serde_json::from_str(response.trim()).unwrap());
        assert!(msg.contains("too many open connections"), "{msg}");
        drop(first);
    }

    #[tokio::test]
    async fn bounded_line_reader() {
        let data: &[u8] = b"abc\n\nlonger-than-eight\ntail";
        let mut reader = BufReader::with_capacity(4, data);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(b"abc".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(Vec::new())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::TooLong
        );

        let mut reader = BufReader::new(&b"tail"[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(b"tail".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Eof
        );

        let mut reader = BufReader::new(&b"12345678\n"[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(b"12345678".to_vec())
        );
    }
}
