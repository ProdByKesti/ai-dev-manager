//! Native lifecycle observations against the actual Core subprocess.
//! Run serially in an isolated Windows logon session.
use super::{negative_acceptance_tests::Server, windows_discovery::DiscoveryClient};

#[test]
fn pending_accept_shutdown_drains_the_service() {
    let mut server = Server::start();
    // Emitted only after ConnectNamedPipe returns ERROR_IO_PENDING.
    server.await_marker("WO123-F3 pending=accept");
    server.shutdown();
    server.await_marker("WO123-F3 cancel=requested-accept");
    // Emitted only after the actual ownership drain reports completion.
    server.await_marker("WO123-F3 service=drained");
}

#[test]
fn pending_read_shutdown_waits_for_confirmed_drainage() {
    let mut server = Server::start();
    server.await_marker("WO123-F3 pending=accept");
    let discovery = DiscoveryClient::open().expect("actual discovery");
    let pipe = discovery
        .connect(4000)
        .expect("actual local pipe connection");
    // No bytes are sent: ReadFile itself must report ERROR_IO_PENDING.
    server.await_marker("WO123-F3 pending=read");
    server.shutdown();
    server.await_marker("WO123-F3 cancel=requested-io");
    server.await_marker("WO123-F3 io=completed");
    server.await_marker("WO123-F3 service=drained");
    drop(pipe);
    let status = discovery.begin_client_shutdown();
    assert_eq!(status.live_slots, 0, "client handles remain live");
    assert_eq!(status.pending, 0, "client operation cleanup unconfirmed");
}

#[test]
fn authenticated_connection_is_revoked_on_shutdown() {
    use std::time::{Duration, Instant};
    let mut server = Server::start();
    let discovery = DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery
        .connect(4000)
        .expect("actual local pipe connection");
    let deadline = Instant::now() + Duration::from_secs(5);
    let auth = pipe
        .authenticate(&discovery, deadline, None)
        .expect("native identity and mutual authentication");
    // These markers establish completed proof verification and a pending request read.
    server.await_marker("stage=server_verify_proof");
    server.await_marker("WO123-F3 pending=read");
    let requested = Instant::now();
    server.request_shutdown();
    server.await_marker("WO123-F31 admission=closed");
    assert!(
        requested.elapsed() < Duration::from_secs(2),
        "admission closure was not prompt"
    );
    let error = auth
        .ping(0x31, deadline)
        .expect_err("revoked connection must not complete dispatch");
    assert_ne!(
        error.kind(),
        std::io::ErrorKind::TimedOut,
        "timeout does not prove revocation"
    );
    drop(pipe);
    let client = discovery.begin_client_shutdown();
    assert_eq!(client.live_slots, 0, "client handles remain live");
    assert_eq!(client.pending, 0, "client cleanup unconfirmed");
    drop(discovery);
    server.wait_shutdown();
    server.assert_no_work_after_closure();
}
