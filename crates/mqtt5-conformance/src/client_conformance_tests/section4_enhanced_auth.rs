use super::common::{
    begin, every_packet_until_quiet, finish, read_connect, start, still_connected, Session, TIMEOUT,
};
use crate::client_conformance_test;
use crate::client_sut::{AuthSpec, ClientSutHandle, ConnectSpec};
use crate::packet_parser::{decode_variable_int, ParsedConnect, ParsedProperties};
use crate::scripted_broker::{
    auth, connack, connack_with_reason, disconnect, property_string, Packet, AUTH,
    PROP_AUTHENTICATION_DATA, PROP_AUTHENTICATION_METHOD,
};
use std::time::Duration;

const METHOD: &str = "M-1";

fn auth_spec() -> AuthSpec {
    AuthSpec {
        method: METHOD.to_owned(),
        initial_response: Some(b"init".to_vec()),
        challenge_response: b"resp".to_vec(),
        abort_after_challenges: None,
    }
}

fn method_property() -> Vec<u8> {
    property_string(PROP_AUTHENTICATION_METHOD, METHOD.as_bytes())
}

fn auth_reason(packet: &Packet) -> u8 {
    packet.body().first().copied().unwrap_or(0x00)
}

fn auth_method(packet: &Packet) -> Option<String> {
    let body = packet.body();
    let (len, start) = decode_variable_int(body, 1)?;
    ParsedProperties::parse(body, start, len as usize)?.authentication_method
}

fn connect_method(connect: &Packet) -> Option<String> {
    ParsedConnect::parse(connect.bytes())
        .expect("client sent a malformed CONNECT")
        .properties
        .authentication_method
}

fn auths(packets: &[Packet]) -> Vec<(u8, Option<String>)> {
    packets
        .iter()
        .filter(|p| p.packet_type() == AUTH)
        .map(|p| (auth_reason(p), auth_method(p)))
        .collect()
}

async fn authenticated(sut: &ClientSutHandle, client_id: &str, keep_alive: Duration) -> Session {
    let spec = ConnectSpec::new(client_id)
        .with_keep_alive(keep_alive)
        .with_authentication(auth_spec());
    let s = start(sut, spec, false, &method_property()).await;
    s.result.as_ref().unwrap();
    s
}

async fn reauthentication_started(s: &mut Session) -> Packet {
    tokio::time::timeout(TIMEOUT, s.client.reauthenticate())
        .await
        .expect("reauthenticate did not return before the exchange")
        .unwrap();
    s.conn
        .next_of_type(AUTH, TIMEOUT)
        .await
        .expect("no re-authentication AUTH")
}

/// [MQTT-4.12.0-7] A Client whose CONNECT has no Authentication Method sends
/// no AUTH when the Server sends one during the connect.
#[client_conformance_test(ids = ["MQTT-4.12.0-7"])]
async fn no_auth_sent_without_authentication_method(sut: ClientSutHandle) {
    let mut pending = begin(&sut, ConnectSpec::new("auth-none")).await;
    let connect = read_connect(&mut pending.conn).await;
    assert_eq!(
        connect_method(&connect),
        None,
        "CONNECT carries no Authentication Method"
    );
    pending.conn.send(&auth(0x18, b"X", &[])).await.unwrap();
    let after = every_packet_until_quiet(&mut pending.conn, Duration::from_secs(3)).await;
    pending.connecting.abort();
    let sent = auths(&after);
    assert!(
        sent.is_empty(),
        "[MQTT-4.12.0-7] client without an Authentication Method in CONNECT sent AUTH (reason, method): {sent:?}"
    );
}

/// [MQTT-4.12.0-7] A Client that can answer challenges but put no
/// Authentication Method in its CONNECT does not answer a Server AUTH during
/// the connect.
#[client_conformance_test(ids = ["MQTT-4.12.0-7"], requires = ["client.enhanced_auth"])]
async fn no_auth_answer_without_announced_method_during_connect(sut: ClientSutHandle) {
    let spec = ConnectSpec::new("auth-quiet-connect").with_unannounced_authentication(auth_spec());
    let mut pending = begin(&sut, spec).await;
    let connect = read_connect(&mut pending.conn).await;
    assert_eq!(
        connect_method(&connect),
        None,
        "CONNECT carries no Authentication Method"
    );
    pending.conn.send(&auth(0x18, b"X", &[])).await.unwrap();
    let after = every_packet_until_quiet(&mut pending.conn, Duration::from_secs(1)).await;
    pending.connecting.abort();
    let sent = auths(&after);
    assert!(
        sent.is_empty(),
        "[MQTT-4.12.0-7] CONNECT had no Authentication Method but the client answered the server AUTH with (reason, method): {sent:?}"
    );
}

/// [MQTT-4.12.0-7] A Client that can answer challenges but put no
/// Authentication Method in its CONNECT does not answer a Server AUTH after
/// the CONNACK.
#[client_conformance_test(ids = ["MQTT-4.12.0-7"], requires = ["client.enhanced_auth"])]
async fn no_auth_answer_without_announced_method_after_connack(sut: ClientSutHandle) {
    let spec = ConnectSpec::new("auth-quiet-session").with_unannounced_authentication(auth_spec());
    let mut s = start(&sut, spec, false, &[]).await;
    s.result.as_ref().unwrap();
    assert_eq!(
        connect_method(&s.connect),
        None,
        "CONNECT carries no Authentication Method"
    );
    s.conn.send(&auth(0x18, b"X", &[])).await.unwrap();
    let after = every_packet_until_quiet(&mut s.conn, Duration::from_secs(1)).await;
    let sent = auths(&after);
    assert!(
        sent.is_empty(),
        "[MQTT-4.12.0-7] after CONNACK, a client with no Authentication Method in CONNECT answered the server AUTH with (reason, method): {sent:?}"
    );
}

/// [MQTT-4.12.0-3] [MQTT-4.12.0-5] The Client answers a Server AUTH during the
/// connect with an AUTH that carries Continue authentication and the
/// Authentication Method of its CONNECT.
#[client_conformance_test(
    ids = ["MQTT-4.12.0-3", "MQTT-4.12.0-5"],
    requires = ["client.enhanced_auth"],
)]
async fn connect_challenge_answered_with_0x18_and_connect_method(sut: ClientSutHandle) {
    let spec = ConnectSpec::new("auth-continue").with_authentication(auth_spec());
    let mut pending = begin(&sut, spec).await;
    let connect = read_connect(&mut pending.conn).await;
    assert_eq!(connect_method(&connect).as_deref(), Some(METHOD));
    pending
        .conn
        .send(&auth(0x18, METHOD.as_bytes(), &[]))
        .await
        .unwrap();
    let reply = pending
        .conn
        .next_of_type(AUTH, TIMEOUT)
        .await
        .expect("the client did not answer the server AUTH");
    pending
        .conn
        .send(&connack(false, &method_property()))
        .await
        .unwrap();
    let result = finish(pending.connecting).await;
    assert_eq!(
        auth_reason(&reply),
        0x18,
        "[MQTT-4.12.0-3] the client answered a server AUTH with reason code 0x{:02X}",
        auth_reason(&reply)
    );
    assert_eq!(
        auth_method(&reply).as_deref(),
        Some(METHOD),
        "[MQTT-4.12.0-5] the client AUTH carries another Authentication Method than its CONNECT"
    );
    result.expect("the enhanced authentication connect completes");
}

/// [MQTT-4.12.0-5] When the Server sends an AUTH naming another
/// Authentication Method, every AUTH the Client sends still carries the
/// method of its CONNECT.
#[client_conformance_test(ids = ["MQTT-4.12.0-5"], requires = ["client.enhanced_auth"])]
async fn client_auth_keeps_connect_method(sut: ClientSutHandle) {
    let spec = ConnectSpec::new("auth-other-method").with_authentication(auth_spec());
    let mut pending = begin(&sut, spec).await;
    read_connect(&mut pending.conn).await;
    pending.conn.send(&auth(0x18, b"OTHER", &[])).await.unwrap();
    let after = every_packet_until_quiet(&mut pending.conn, Duration::from_millis(1500)).await;
    pending.connecting.abort();
    let wrong: Vec<_> = auths(&after)
        .into_iter()
        .filter(|(_, method)| method.as_deref() != Some(METHOD))
        .collect();
    assert!(
        wrong.is_empty(),
        "[MQTT-4.12.0-5] the client sent AUTH with another Authentication Method than its CONNECT (reason, method): {wrong:?}"
    );
}

/// [MQTT-4.12.1-1] [MQTT-4.12.0-3] [MQTT-4.12.0-5] A re-authentication starts
/// with AUTH Re-authenticate carrying the original Authentication Method, and
/// the Client answers the Server's challenge with Continue authentication and
/// the same method.
#[client_conformance_test(
    ids = ["MQTT-4.12.1-1", "MQTT-4.12.0-3", "MQTT-4.12.0-5"],
    requires = ["client.enhanced_auth"],
)]
async fn reauthentication_uses_0x19_and_original_method(sut: ClientSutHandle) {
    let mut s = authenticated(&sut, "auth-reauth", Duration::from_secs(60)).await;
    let first = reauthentication_started(&mut s).await;
    assert_eq!(
        auth_reason(&first),
        0x19,
        "[MQTT-4.12.1-1] re-authentication AUTH reason code"
    );
    assert_eq!(
        auth_method(&first).as_deref(),
        Some(METHOD),
        "[MQTT-4.12.1-1] re-authentication carries another Authentication Method than the original"
    );
    s.conn
        .send(&auth(
            0x18,
            METHOD.as_bytes(),
            &property_string(PROP_AUTHENTICATION_DATA, b"chal"),
        ))
        .await
        .unwrap();
    let answer = s
        .conn
        .next_of_type(AUTH, TIMEOUT)
        .await
        .expect("the client did not answer the re-authentication challenge");
    assert_eq!(
        auth_reason(&answer),
        0x18,
        "[MQTT-4.12.0-3] the client answered a re-authentication challenge with reason code 0x{:02X}",
        auth_reason(&answer)
    );
    assert_eq!(
        auth_method(&answer).as_deref(),
        Some(METHOD),
        "[MQTT-4.12.0-5] the re-authentication answer carries another Authentication Method"
    );
}

/// [MQTT-4.12.1-2] [MQTT-4.13.2-1] A Server DISCONNECT 0x87 during a
/// re-authentication fails it, and the Client closes the Network Connection.
#[client_conformance_test(
    ids = ["MQTT-4.12.1-2", "MQTT-4.13.2-1"],
    requires = ["client.enhanced_auth"],
)]
async fn disconnect_during_reauthentication_closes_connection(sut: ClientSutHandle) {
    let mut s = authenticated(&sut, "auth-reauth-disc", Duration::from_secs(1)).await;
    reauthentication_started(&mut s).await;
    s.conn.send(&disconnect(0x87)).await.unwrap();
    let close = s.conn.observe_close(Duration::from_secs(4)).await;
    assert!(
        close.closed,
        "[MQTT-4.12.1-2] [MQTT-4.13.2-1] after a server DISCONNECT 0x87 during re-authentication the client left the network connection open for 4s (is_connected={})",
        still_connected(&s.client).await
    );
}

/// [MQTT-4.12.1-2] A Server AUTH whose Reason Code is not an Authenticate
/// Reason Code (0x87) fails a re-authentication, and the Client closes the
/// Network Connection.
#[client_conformance_test(ids = ["MQTT-4.12.1-2"], requires = ["client.enhanced_auth"])]
async fn failed_reauthentication_closes_connection(sut: ClientSutHandle) {
    let mut s = authenticated(&sut, "auth-reauth-fail", Duration::from_secs(60)).await;
    reauthentication_started(&mut s).await;
    s.conn.send(&[0xF0, 0x02, 0x87, 0x00]).await.unwrap();
    let close = s.conn.observe_close(Duration::from_secs(4)).await;
    assert!(
        close.closed,
        "[MQTT-4.12.1-2] after a server AUTH with the invalid Reason Code 0x87 during re-authentication the client left the network connection open for 4s (is_connected={})",
        still_connected(&s.client).await
    );
}

/// [MQTT-4.13.2-1] A CONNACK 0x8C or 0x87 in the middle of an enhanced
/// authentication fails the connect, and the Client closes the Network
/// Connection.
#[client_conformance_test(ids = ["MQTT-4.13.2-1"], requires = ["client.enhanced_auth"])]
async fn connack_failure_during_authentication_closes_connection(sut: ClientSutHandle) {
    for reason in [0x8C, 0x87] {
        let spec = ConnectSpec::new(&format!("auth-refused-{reason:02x}"))
            .with_authentication(auth_spec());
        let mut pending = begin(&sut, spec).await;
        read_connect(&mut pending.conn).await;
        pending
            .conn
            .send(&auth(0x18, METHOD.as_bytes(), &[]))
            .await
            .unwrap();
        pending
            .conn
            .next_of_type(AUTH, TIMEOUT)
            .await
            .expect("the client did not answer the server AUTH");
        pending
            .conn
            .send(&connack_with_reason(false, reason, &[]))
            .await
            .unwrap();
        let close = pending.conn.observe_close(Duration::from_secs(3)).await;
        let result = finish(pending.connecting).await;
        assert!(
            result.is_err(),
            "a CONNACK 0x{reason:02X} must fail the connect: {result:?}"
        );
        assert!(
            close.closed,
            "[MQTT-4.13.2-1] after CONNACK 0x{reason:02X} during enhanced authentication the client left the network connection open for 3s"
        );
    }
}
