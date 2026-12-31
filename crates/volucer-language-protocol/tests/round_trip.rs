//! Both halves of the protocol, talking to each other.
//!
//! The unit tests drive one half against a scripted stream, which proves the framing but not that
//! the two halves agree. These tests run [`LanguageChannel`] and [`RuntimeChannel`] against each
//! other over a socket pair, so a field one side writes and the other cannot read is a failing test
//! rather than a desynchronised connection in production.

use std::net::{TcpListener, TcpStream};
use std::thread;

use volucer_language_protocol::{
    Hello, HelloAck, Inbound, LanguageChannel, RequestEnd, RequestHead, RuntimeChannel,
    StreamChunk, StreamedResponse, PROTOCOL_VERSION,
};

fn ack() -> HelloAck {
    HelloAck {
        protocol_version: PROTOCOL_VERSION,
        runtime: "volucer-php".into(),
        language: "php".into(),
        language_version: "8.5.12".into(),
        no_checksum: false,
        plugin_abi: 0x0100_0000,
        modes: vec!["worker".into()],
        capabilities: vec!["streaming".into()],
    }
}

fn hello() -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        no_checksum: false,
        plugin_abi: 0x0100_0000,
    }
}

fn request_head(path: &str, body: Option<u64>) -> RequestHead {
    RequestHead {
        method: if body == Some(0) || body.is_none() {
            "GET".into()
        } else {
            "POST".into()
        },
        uri: path.into(),
        headers: vec![("accept".into(), "*/*".into())],
        body_len: body,
        is_secure: false,
        remote_addr: None,
        script: None,
        mode: Some("worker".into()),
    }
}

/// Start a runtime on a background thread and return the client side connected to it.
fn connected_runtime<F>(serve: F) -> (TcpStream, thread::JoinHandle<()>)
where
    F: FnOnce(RuntimeChannel<TcpStream, TcpStream>) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let peer = stream.try_clone().unwrap();
        let runtime = RuntimeChannel::new(stream, peer);
        serve(runtime);
    });

    let client = TcpStream::connect(address).unwrap();
    (client, handle)
}

#[test]
fn a_request_and_its_buffered_response_cross_both_halves() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        assert_eq!(head.method, "POST");
        assert_eq!(head.uri, "/echo?x=1");
        let body = runtime.read_body(head.body_len).unwrap();
        assert_eq!(body, b"hello");

        runtime
            .respond(
                201,
                vec![
                    ("x-echo".into(), "yes".into()),
                    ("x-echo".into(), "twice".into()),
                ],
                b"world",
                &RequestEnd::default(),
            )
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();

    let answer = channel
        .request(&request_head("/echo?x=1", Some(5)), b"hello")
        .unwrap();

    assert_eq!(answer.head.status, 201);
    assert_eq!(answer.body, b"world");
    // A repeated header must survive; the wire carries a list, not a map.
    assert_eq!(
        answer
            .head
            .headers
            .iter()
            .filter(|(name, _)| name == "x-echo")
            .count(),
        2
    );
    runtime.join().unwrap();
}

#[test]
fn an_empty_request_body_is_answered_without_waiting_for_a_frame() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        assert_eq!(head.body_len, Some(0));
        // If `read_body` waited here, this test would hang rather than fail.
        assert!(runtime.read_body(head.body_len).unwrap().is_empty());
        runtime
            .respond(204, Vec::new(), b"", &RequestEnd::default())
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    let answer = channel
        .request(&request_head("/empty", Some(0)), b"")
        .unwrap();
    assert_eq!(answer.head.status, 204);
    assert!(answer.body.is_empty());
    runtime.join().unwrap();
}

#[test]
fn an_empty_streamed_request_body_still_sends_a_last_frame() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        assert_eq!(head.body_len, None);
        // Without the empty LAST frame this read would hang rather than fail.
        assert!(runtime.read_body(head.body_len).unwrap().is_empty());
        runtime
            .respond(204, Vec::new(), b"", &RequestEnd::default())
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    let answer = channel
        .request(&request_head("/streamed-empty", None), b"")
        .unwrap();
    assert_eq!(answer.head.status, 204);
    runtime.join().unwrap();
}

#[test]
fn a_body_larger_than_one_frame_is_reassembled() {
    let body = vec![b'z'; volucer_language_protocol::MAX_BODY_CHUNK + 37];

    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        let received = runtime.read_body(head.body_len).unwrap();
        // Echo it back, which also crosses the multi-frame path in the other direction.
        runtime
            .respond(200, Vec::new(), &received, &RequestEnd::default())
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    let answer = channel
        .request(&request_head("/big", Some(body.len() as u64)), &body)
        .unwrap();
    assert_eq!(answer.body.len(), body.len());
    assert_eq!(answer.body, body);
    runtime.join().unwrap();
}

#[test]
fn a_streamed_response_is_read_until_end() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        runtime.read_body(head.body_len).unwrap();
        runtime
            .respond_stream(200, vec![("transfer-encoding".into(), "chunked".into())])
            .unwrap();
        runtime.stream_chunk(b"first", false).unwrap();
        runtime.stream_chunk(b"second", true).unwrap();
        runtime.finish(&RequestEnd::default()).unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    let opening = channel
        .request_streaming(&request_head("/stream", Some(0)), b"")
        .unwrap();
    let StreamedResponse::Streamed(head) = opening else {
        panic!("the runtime declared a streamed body");
    };
    assert_eq!(head.status, 200);

    assert_eq!(
        channel.next_chunk().unwrap(),
        StreamChunk::Chunk(b"first".to_vec())
    );
    assert_eq!(
        channel.next_chunk().unwrap(),
        StreamChunk::Chunk(b"second".to_vec())
    );
    assert!(matches!(
        channel.next_chunk().unwrap(),
        StreamChunk::Last { .. }
    ));
    runtime.join().unwrap();
}

#[test]
fn the_handshake_settles_the_checksum_policy_on_both_ends() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        let mut agreement = ack();
        agreement.no_checksum = true;
        let hello = runtime.accept(&agreement).unwrap();
        assert!(hello.no_checksum);
        assert_eq!(
            runtime.checksum(),
            volucer_language_protocol::Checksum::Optional
        );
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        runtime.read_body(head.body_len).unwrap();
        runtime
            .respond(200, Vec::new(), b"ok", &RequestEnd::default())
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    let mut offer = hello();
    offer.no_checksum = true;
    channel.handshake(&offer).unwrap();
    assert_eq!(
        channel.checksum(),
        volucer_language_protocol::Checksum::Optional
    );

    let answer = channel
        .request(&request_head("/unchecked", Some(0)), b"")
        .unwrap();
    assert_eq!(answer.body, b"ok");
    runtime.join().unwrap();
}

#[test]
fn a_runtime_that_declines_the_checksum_offer_keeps_verification_on() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        // `ack()` has `no_checksum: false`, so the runtime must decline the client's offer.
        let hello = runtime.accept(&ack()).unwrap();
        assert!(hello.no_checksum);
        assert_eq!(
            runtime.checksum(),
            volucer_language_protocol::Checksum::Required
        );
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        runtime.read_body(head.body_len).unwrap();
        runtime
            .respond(200, Vec::new(), b"ok", &RequestEnd::default())
            .unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    let mut offer = hello();
    offer.no_checksum = true;
    channel.handshake(&offer).unwrap();
    assert_eq!(
        channel.checksum(),
        volucer_language_protocol::Checksum::Required
    );

    let answer = channel
        .request(&request_head("/checked", Some(0)), b"")
        .unwrap();
    assert_eq!(answer.body, b"ok");
    runtime.join().unwrap();
}

#[test]
fn a_ping_is_answered_by_the_runtime_layer_itself() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        // A PING never surfaces as an `Inbound`; the channel answers it while waiting for work.
        assert!(runtime.read_instruction().unwrap().is_none());
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    channel.ping().unwrap();

    // Closing the client side ends the runtime's loop.
    drop(channel);
    runtime.join().unwrap();
}

#[test]
fn a_control_instruction_reaches_the_runtime() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Control(control)) = runtime.read_instruction().unwrap() else {
            panic!("expected a control instruction");
        };
        assert_eq!(control, volucer_language_protocol::Control::Recycle);
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    channel
        .control(&volucer_language_protocol::Control::Recycle)
        .unwrap();
    drop(channel);
    runtime.join().unwrap();
}

#[test]
fn a_runtime_error_is_reported_without_breaking_the_connection() {
    let (client, runtime) = connected_runtime(|mut runtime| {
        runtime.accept(&ack()).unwrap();
        let Some(Inbound::Request(head)) = runtime.read_instruction().unwrap() else {
            panic!("expected a request");
        };
        runtime.read_body(head.body_len).unwrap();
        runtime.fail("the application threw", false).unwrap();
    });

    let mut channel = LanguageChannel::new(client.try_clone().unwrap(), client);
    channel.handshake(&hello()).unwrap();
    let error = channel
        .request(&request_head("/boom", Some(0)), b"")
        .unwrap_err();
    assert!(!error.is_fatal());
    runtime.join().unwrap();
}
