//! WO126: actual native server, identity and authentication; serial execution.
use super::{
    client_protocol, negative_acceptance_tests::Server, windows_discovery::DiscoveryClient,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum Outcome {
    Accepted,
    RejectAfterClose,
    Rejected,
    Shutdown,
}

fn with_response(
    action: impl FnOnce(
        &mut Server,
        &mut super::windows_pipe_owner::ClientKeyAuthenticated<'_, '_, '_>,
        &[u8],
        &[u8],
        Instant,
    ) -> Outcome,
) {
    let mut server = Server::start();
    let discovery = DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let deadline = Instant::now() + Duration::from_secs(5);
    let outcome = {
        let mut auth = pipe
            .authenticate(&discovery, deadline, None)
            .expect("production identity and mutual authentication");
        let request = client_protocol::ping_request(126).expect("typed request");
        auth.send_test_frame(&request, deadline)
            .expect("send typed request");
        let response = auth
            .receive_test_frame(deadline)
            .expect("receive typed response");
        assert!(client_protocol::validate_ping_response(&response, 126));
        server.await_event("WO126 stage=response_written");
        // The server emitted this only when the completion ReadFile returned ERROR_IO_PENDING.
        server.await_event("WO123-F3 pending=read");
        action(&mut server, &mut auth, &request, &response, deadline)
    };
    drop(pipe);
    let status = discovery.begin_client_shutdown();
    assert_eq!(status.live_slots, 0, "client handles remain live");
    assert_eq!(status.pending, 0, "client cleanup unconfirmed");
    drop(discovery);
    match outcome {
        Outcome::Accepted => {
            server.await_event("WO126 stage=completion_accepted");
        }
        Outcome::RejectAfterClose => {
            server.await_event("core: IPC connection rejected");
        }
        Outcome::Rejected => {}
        Outcome::Shutdown => {
            server.wait_shutdown();
            server.assert_no_work_after_closure();
            return;
        }
    }
    super::ping(127).expect("service must recover for an authorized client");
    server.shutdown();
}

#[test]
fn response_stays_connected_through_recheck_and_explicit_completion() {
    with_response(|_, auth, request, response, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        let (completion, ack) = auth.test_completion(request, response);
        auth.send_test_frame(&completion, deadline)
            .expect("send completion");
        assert_eq!(
            auth.receive_test_frame(deadline)
                .expect("completion acknowledgement"),
            ack
        );
        Outcome::Accepted
    });
}

#[test]
fn peer_close_before_completion_is_rejected() {
    with_response(|_, auth, _, _, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        Outcome::RejectAfterClose
    });
}

#[test]
fn invalid_completion_is_rejected() {
    with_response(|server, auth, request, response, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        let (mut completion, _) = auth.test_completion(request, response);
        *completion.last_mut().unwrap() ^= 1;
        auth.send_test_frame(&completion, deadline)
            .expect("send invalid completion");
        assert!(
            auth.receive_test_frame(deadline).is_err(),
            "invalid completion received acknowledgement"
        );
        server.await_event("core: IPC connection rejected");
        Outcome::Rejected
    });
}

#[test]
fn missing_completion_expires_and_is_rejected() {
    with_response(|server, auth, _, _, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        // Keep the connection open until the server's own deadline rejects it.
        server.await_event("core: IPC connection rejected");
        Outcome::Rejected
    });
}

#[test]
fn shutdown_during_completion_cancels_and_drains() {
    with_response(|server, auth, _, _, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        server.request_shutdown();
        server.await_event("WO123-F31 admission=closed");
        Outcome::Shutdown
    });
}

#[test]
fn completion_replayed_from_another_authenticated_connection_is_rejected() {
    let mut previous = None;
    with_response(|_, auth, request, response, deadline| {
        auth.test_response_recheck(deadline)
            .expect("first real server recheck");
        previous = Some(auth.test_completion(request, response).0);
        Outcome::RejectAfterClose
    });
    with_response(|server, auth, request, response, deadline| {
        auth.test_response_recheck(deadline)
            .expect("second real server recheck");
        let current = auth.test_completion(request, response).0;
        let stale = previous.as_ref().expect("first completion");
        assert_ne!(
            &current, stale,
            "fresh authenticated exchange must change completion binding"
        );
        auth.send_test_frame(stale, deadline)
            .expect("send stale completion");
        assert!(
            auth.receive_test_frame(deadline).is_err(),
            "stale completion was acknowledged"
        );
        server.await_event("core: IPC connection rejected");
        Outcome::Rejected
    });
}

#[test]
fn unexpected_frame_after_acknowledgement_is_rejected() {
    with_response(|server, auth, request, response, deadline| {
        auth.test_response_recheck(deadline)
            .expect("real post-response server recheck");
        let (completion, ack) = auth.test_completion(request, response);
        auth.send_test_frame(&completion, deadline)
            .expect("send completion");
        assert_eq!(
            auth.receive_test_frame(deadline)
                .expect("completion acknowledgement"),
            ack
        );
        auth.send_test_frame(request, deadline)
            .expect("send unexpected follow-up");
        assert!(
            auth.receive_test_frame(deadline).is_err(),
            "unexpected follow-up received response"
        );
        server.await_event("core: IPC connection rejected");
        Outcome::Rejected
    });
}
