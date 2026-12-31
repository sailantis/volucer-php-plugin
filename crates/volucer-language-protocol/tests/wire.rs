//! The protocol pinned end to end: the bytes one side writes are the bytes the other reads.
//!
//! Every test here drives [`LanguageChannel`] against a scripted runtime over a `Cursor`, which is
//! the same code path the host uses over a socket. The two ends are the crate and the runtime a
//! plugin implements, so a wire change that only one of them learned shows up as a failing test
//! rather than as a desynchronised connection in production.

use volucer_language_protocol::{
    channel::{FIRST_REQUEST_ID, UNSOLICITED},
    flags, read_header, read_payload, write_frame, Checksum, Control, ErrorReport, Header, Hello,
    HelloAck, Json, LanguageChannel, LogRecord, MessageType, ProtocolError, RequestEnd,
    RequestHead, ResponseHead, StreamChunk, StreamedResponse, HEADER_LEN, PROTOCOL_VERSION,
};

/// Encode a scripted runtime's frames into the bytes a client will read.
fn runtime_bytes(frames: &[(MessageType, u16, Vec<u8>)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, (message_type, extra_flags, payload)) in frames.iter().enumerate() {
        let mut header = Header::new(*message_type, 1, payload, Checksum::Required);
        header.flags |= extra_flags;
        // The first frame is the handshake answer, which is unsolicited.
        if index == 0 {
            header.request_id = UNSOLICITED;
        }
        write_frame(&mut bytes, header, payload).unwrap();
    }
    bytes
}

fn hello_ack() -> Vec<u8> {
    HelloAck {
        protocol_version: PROTOCOL_VERSION,
        runtime: "volucer-php".into(),
        language: "php".into(),
        language_version: "8.5.12".into(),
        no_checksum: false,
        plugin_abi: 0x0100_0000,
        modes: vec!["worker".into(), "per_request".into()],
        capabilities: vec!["uploads".into(), "streaming".into()],
    }
    .encode()
    .unwrap()
}

fn request_head() -> RequestHead {
    RequestHead {
        method: "POST".into(),
        uri: "/echo?x=1".into(),
        headers: vec![("content-type".into(), "text/plain".into())],
        body_len: Some(4),
        is_secure: true,
        remote_addr: Some("127.0.0.1:5000".into()),
        script: Some("/srv/app/public/index.php".into()),
        mode: Some("worker".into()),
    }
}

#[test]
fn a_handshake_reports_the_runtime_identity_and_capabilities() {
    let mut channel = LanguageChannel::new(
        std::io::Cursor::new(runtime_bytes(&[(MessageType::HelloAck, 0, hello_ack())])),
        Vec::new(),
    );

    let ack = channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0x0100_0000,
        })
        .unwrap();

    assert_eq!(ack.runtime, "volucer-php");
    assert_eq!(ack.language_version, "8.5.12");
    assert_eq!(ack.modes, vec!["worker", "per_request"]);
    assert_eq!(ack.capabilities, vec!["uploads", "streaming"]);
}

#[test]
fn a_handshake_with_a_different_protocol_version_is_refused() {
    let mut wrong = hello_ack().to_vec();
    // The protocol version is a JSON field; decode it, change it, re-encode.
    let mut ack: HelloAck = serde_json::from_slice(&wrong).unwrap();
    ack.protocol_version = PROTOCOL_VERSION + 1;
    wrong = serde_json::to_vec(&ack).unwrap();

    let mut channel = LanguageChannel::new(
        std::io::Cursor::new(runtime_bytes(&[(MessageType::HelloAck, 0, wrong)])),
        Vec::new(),
    );

    let error = channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap_err();

    assert!(matches!(
        error,
        ProtocolError::UnsupportedVersion { found, .. } if found == PROTOCOL_VERSION + 1
    ));
}

#[test]
fn checksums_are_only_optional_when_both_ends_agree() {
    let mut agreeing = hello_ack();
    let mut ack: HelloAck = serde_json::from_slice(&agreeing).unwrap();
    ack.no_checksum = true;
    agreeing = serde_json::to_vec(&ack).unwrap();

    let mut channel = LanguageChannel::new(
        std::io::Cursor::new(runtime_bytes(&[(MessageType::HelloAck, 0, agreeing)])),
        Vec::new(),
    );
    channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: true,
            plugin_abi: 0,
        })
        .unwrap();
    assert_eq!(channel.checksum(), Checksum::Optional);

    // A runtime that ignores the offer keeps the check on.
    let mut refusing = LanguageChannel::new(
        std::io::Cursor::new(runtime_bytes(&[(MessageType::HelloAck, 0, hello_ack())])),
        Vec::new(),
    );
    refusing
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: true,
            plugin_abi: 0,
        })
        .unwrap();
    assert_eq!(refusing.checksum(), Checksum::Required);
}

#[test]
fn a_frame_without_a_checksum_is_refused_under_the_required_policy() {
    let mut bytes = Vec::new();
    let payload = b"{}".to_vec();
    let mut header = Header::new(MessageType::Request, 1, &payload, Checksum::Optional);
    header.flags |= flags::NO_CHECKSUM;
    write_frame(&mut bytes, header, &payload).unwrap();

    let mut reader = std::io::Cursor::new(bytes);
    let error = read_header(&mut reader, Checksum::Required).unwrap_err();
    assert!(matches!(error, ProtocolError::UncheckedFrame { .. }));
}

#[test]
fn a_frame_without_a_checksum_is_accepted_under_the_optional_policy() {
    let mut bytes = Vec::new();
    let payload = b"{}".to_vec();
    let mut header = Header::new(MessageType::Request, 1, &payload, Checksum::Optional);
    header.flags |= flags::NO_CHECKSUM;
    write_frame(&mut bytes, header, &payload).unwrap();

    let mut reader = std::io::Cursor::new(bytes);
    let header = read_header(&mut reader, Checksum::Optional)
        .unwrap()
        .unwrap();
    assert!(header.declares_no_checksum());
}

#[test]
fn a_corrupt_payload_is_refused_rather_than_delivered() {
    let frames = runtime_bytes(&[(MessageType::HelloAck, 0, hello_ack())]);
    // Flip one byte of the payload, leaving the header and its checksum intact.
    let mut corrupt = frames;
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;

    let mut channel = LanguageChannel::new(std::io::Cursor::new(corrupt), Vec::new());
    let error = channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap_err();

    assert!(
        matches!(error, ProtocolError::ChecksumMismatch { .. }),
        "a corrupted payload must be refused, got {error:?}"
    );
}

#[test]
fn a_streamed_response_ends_at_end_not_at_its_head() {
    let mut bytes = runtime_bytes(&[
        (MessageType::HelloAck, 0, hello_ack()),
        (MessageType::Response, flags::STREAMED, {
            ResponseHead {
                status: 200,
                headers: vec![("transfer-encoding".into(), "chunked".into())],
                body_len: None,
            }
            .encode()
            .unwrap()
        }),
        (MessageType::Body, 0, b"part-one".to_vec()),
        (MessageType::Body, flags::LAST, b"part-two".to_vec()),
        (MessageType::End, 0, RequestEnd::default().encode().unwrap()),
    ]);

    // The response frames belong to request 1; only the handshake is unsolicited.
    let mut channel =
        LanguageChannel::new(std::io::Cursor::new(std::mem::take(&mut bytes)), Vec::new());
    channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap();

    let opening = channel.request_streaming(&request_head(), b"body").unwrap();
    let StreamedResponse::Streamed(head) = opening else {
        panic!("the runtime declared a streamed body");
    };
    assert_eq!(head.status, 200);
    assert!(channel.is_streaming());

    assert_eq!(
        channel.next_chunk().unwrap(),
        StreamChunk::Chunk(b"part-one".to_vec())
    );
    assert_eq!(
        channel.next_chunk().unwrap(),
        StreamChunk::Chunk(b"part-two".to_vec())
    );
    assert!(matches!(
        channel.next_chunk().unwrap(),
        StreamChunk::Last { .. }
    ));
    assert!(!channel.is_streaming());
}

#[test]
fn a_runtime_that_declines_to_stream_is_reported_as_buffered() {
    let bytes = runtime_bytes(&[
        (MessageType::HelloAck, 0, hello_ack()),
        (MessageType::Response, 0, {
            ResponseHead {
                status: 200,
                headers: Vec::new(),
                body_len: Some(2),
            }
            .encode()
            .unwrap()
        }),
        (MessageType::Body, flags::LAST, b"ok".to_vec()),
        (MessageType::End, 0, RequestEnd::default().encode().unwrap()),
    ]);

    let mut channel = LanguageChannel::new(std::io::Cursor::new(bytes), Vec::new());
    channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap();

    let opening = channel.request_streaming(&request_head(), b"body").unwrap();
    let StreamedResponse::Buffered(answer) = opening else {
        panic!("a response without STREAMED is buffered");
    };
    assert_eq!(answer.body, b"ok");
}

#[test]
fn a_remote_error_does_not_mark_the_stream_fatal() {
    let report = ErrorReport {
        message: "the application threw".into(),
        fatal: false,
    };
    let mut bytes = runtime_bytes(&[
        (MessageType::HelloAck, 0, hello_ack()),
        (MessageType::Error, 0, serde_json::to_vec(&report).unwrap()),
    ]);
    let mut channel =
        LanguageChannel::new(std::io::Cursor::new(std::mem::take(&mut bytes)), Vec::new());
    channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap();

    let error = channel.request(&request_head(), b"body").unwrap_err();
    assert!(matches!(error, ProtocolError::Remote { .. }));
    assert!(!error.is_fatal());
}

#[test]
fn a_truncated_header_is_not_read_as_a_clean_close() {
    let bytes = vec![0u8; HEADER_LEN - 1];
    let mut reader = std::io::Cursor::new(bytes);
    let error = read_header(&mut reader, Checksum::Required).unwrap_err();
    assert!(matches!(error, ProtocolError::TruncatedHeader));
}

#[test]
fn an_empty_stream_before_a_header_is_a_clean_close() {
    let mut reader = std::io::Cursor::new(Vec::new());
    assert!(read_header(&mut reader, Checksum::Required)
        .unwrap()
        .is_none());
}

#[test]
fn a_truncated_payload_is_reported_with_its_offset() {
    let mut reader = std::io::Cursor::new(b"abc".to_vec());
    let error = read_payload(&mut reader, 8).unwrap_err();
    assert!(matches!(
        error,
        ProtocolError::TruncatedFrame {
            offset: 3,
            needed: 8
        }
    ));
}

#[test]
fn request_ids_start_at_one_so_zero_can_mean_unsolicited() {
    assert_eq!(FIRST_REQUEST_ID, 1);
    assert_eq!(UNSOLICITED, 0);
}

#[test]
fn a_control_instruction_survives_the_wire() {
    let control = Control::Drain { deadline_ms: 250 };
    let payload = control.encode().unwrap();
    let header = Header::new(
        MessageType::Control,
        UNSOLICITED,
        &payload,
        Checksum::Required,
    );

    let mut sink = Vec::new();
    write_frame(&mut sink, header, &payload).unwrap();

    let mut reader = std::io::Cursor::new(sink);
    let decoded_header = read_header(&mut reader, Checksum::Required)
        .unwrap()
        .unwrap();
    assert_eq!(decoded_header.message_type, MessageType::Control);
    let decoded = read_payload(&mut reader, decoded_header.payload_len as usize).unwrap();
    assert_eq!(Control::decode(&decoded).unwrap(), control);
}

#[test]
fn a_log_frame_between_body_frames_is_collected_by_a_buffered_request() {
    let log = LogRecord {
        level: 3,
        message: "processing".into(),
        target: Some("app".into()),
    }
    .encode()
    .unwrap();
    let bytes = runtime_bytes(&[
        (MessageType::HelloAck, 0, hello_ack()),
        (MessageType::Response, 0, {
            ResponseHead {
                status: 200,
                headers: Vec::new(),
                body_len: Some(3),
            }
            .encode()
            .unwrap()
        }),
        (MessageType::Log, 0, log),
        (MessageType::Body, flags::LAST, b"abc".to_vec()),
        (MessageType::End, 0, RequestEnd::default().encode().unwrap()),
    ]);

    let mut channel = LanguageChannel::new(std::io::Cursor::new(bytes), Vec::new());
    channel
        .handshake(&Hello {
            protocol_version: PROTOCOL_VERSION,
            no_checksum: false,
            plugin_abi: 0,
        })
        .unwrap();

    let answer = channel.request(&request_head(), b"body").unwrap();
    assert_eq!(answer.body, b"abc");
    assert_eq!(
        answer.logs.len(),
        1,
        "the log frame must be kept with the response"
    );
    assert_eq!(answer.logs[0].message, "processing");
}
