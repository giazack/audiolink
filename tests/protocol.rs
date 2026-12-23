use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::thread;

use audiolink::{auth, net, proto};

fn tokens() -> ([u8; 32], [u8; 32], [u8; 32]) {
    ([0x11u8; 32], [0x11u8; 32], [0x22u8; 32])
}

#[test]
fn handshake_e_audio_bit_exact() {
    let (server_token, client_token, _) = tokens();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        net::server_handshake(&mut s, &server_token).unwrap();
        net::session_timeouts(&s).unwrap();
        let mut received = Vec::new();
        for i in 0..3u32 {
            let (payload, seq) = net::read_audio(&mut s).unwrap();
            assert_eq!(seq, i);
            received.extend_from_slice(&payload);
        }
        received
    });

    let mut client = net::connect(&addr.to_string()).unwrap();
    net::client_handshake(&mut client, &client_token).unwrap();
    let mut sent = Vec::new();
    for i in 0..3u32 {
        let payload: Vec<u8> = (0..proto::CHUNK_BYTES)
            .map(|b| ((b + i as usize) % 251) as u8)
            .collect();
        net::write_audio(&mut client, &payload, i).unwrap();
        sent.extend_from_slice(&payload);
    }
    assert_eq!(server.join().unwrap(), sent);
}

#[test]
fn token_errato_rifiutato_da_entrambi() {
    let (server_token, _, wrong_token) = tokens();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let res = net::server_handshake(&mut s, &server_token);
        assert!(matches!(res, Err(auth::AuthError::BadToken)));
    });

    let mut client = net::connect(&addr.to_string()).unwrap();
    let res = net::client_handshake(&mut client, &wrong_token);
    assert!(res.is_err());
    server.join().unwrap();
}

#[test]
fn audio_prima_dell_handshake_rifiutato() {
    let (token, _, _) = tokens();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let res = net::server_handshake(&mut s, &token);
        assert!(matches!(res, Err(auth::AuthError::BadToken)));
    });

    let mut client = TcpStream::connect(addr).unwrap();
    // Il server invia CHALLENGE; il client prova a mandare AUDIO senza autenticarsi.
    let (h, _) = proto::read_frame(&mut client).unwrap();
    assert_eq!(h.kind, proto::KIND_CHALLENGE);
    proto::write_frame(&mut client, proto::KIND_AUDIO, &[0u8; proto::CHUNK_BYTES], 0).unwrap();
    server.join().unwrap();
}

#[test]
fn payload_oversized_non_accettato() {
    let (token, _, _) = tokens();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        net::server_handshake(&mut s, &token).unwrap();
        assert!(matches!(
            net::read_audio(&mut s),
            Err(proto::ProtoError::PayloadTooLarge(_))
        ));
    });

    let mut client = net::connect(&addr.to_string()).unwrap();
    net::client_handshake(&mut client, &token).unwrap();
    client
        .write_all(&proto::encode_header(proto::KIND_AUDIO, proto::MAX_PAYLOAD as u32 + 4, 0))
        .unwrap();
    server.join().unwrap();
}

#[test]
fn challenge_non_riflesso() {
    let (token, _, _) = tokens();
    let ns = [7u8; 32];
    let nc = [9u8; 32];
    let client_proof = auth::client_mac(&token, &ns, &nc);
    // Un attaccante che riflette il CHALLENGE come AUTH_OK non può forgiare il MAC server.
    let server_proof = auth::server_mac(&token, &ns, &nc);
    assert_ne!(client_proof, server_proof);
    assert!(!auth::ct_eq(&client_proof, &server_proof));
}

#[test]
fn auth_ok_rimandato_fino_a_sessione_pronta() {
    let (token, _, _) = tokens();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (verified_tx, verified_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let proof = net::server_verify(&mut s, &token).unwrap();
        verified_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        net::send_auth_ok(&mut s, &proof).unwrap();
    });

    let mut client = net::connect(&addr.to_string()).unwrap();
    let client_thread = thread::spawn(move || {
        net::client_handshake(&mut client, &token).unwrap();
        client
    });
    verified_rx.recv().unwrap();
    thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        !client_thread.is_finished(),
        "il client non deve ricevere AUTH_OK prima della fase 2"
    );
    go_tx.send(()).unwrap();
    let _client = client_thread.join().unwrap();
    server.join().unwrap();
}
