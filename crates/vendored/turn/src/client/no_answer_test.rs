//! Roomler patch (#2781): an allocation no server answers says so.

use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

use super::*;

async fn asks(server: SocketAddr) -> Client {
    let client = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: server.to_string(),
        username: "user".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        // Seven tries inside 1.3 s, not the 7.8 s of the default.
        rto_in_ms: 10,
        conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    client
}

async fn allocate_error(client: &Client) -> Error {
    match timeout(Duration::from_secs(20), client.allocate()).await {
        Ok(Ok(_)) => panic!("an allocation from a server that gives none"),
        Ok(Err(err)) => err,
        Err(_) => panic!("the allocation never ended"),
    }
}

/// Nobody answers: the error is the transaction's, not "attribute not found",
/// which is what reading a NONCE from the message nobody sent came to.
#[tokio::test]
async fn an_allocation_nobody_answers_says_all_its_tries_failed() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = asks(silent.local_addr().unwrap()).await;
    let err = allocate_error(&client).await;
    client.close().await.unwrap();
    assert_eq!(err, Error::ErrAllRetransmissionsFailed, "{err}");
}

/// A server that answers without a NONCE did answer: the error stays the one
/// about its message.
#[tokio::test]
async fn an_answer_without_a_nonce_is_not_read_as_no_answer() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = asks(server.local_addr().unwrap()).await;
    let answering = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = server.recv_from(&mut buf).await {
            let mut request = Message::new();
            request.raw = buf[..n].to_vec();
            if request.decode().is_err() {
                continue;
            }
            // The setters are not `Send`: built and dropped before the send.
            let answer = {
                let setters: Vec<Box<dyn Setter>> = vec![
                    Box::new(request),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                ];
                let mut answer = Message::new();
                answer.build(&setters).unwrap();
                answer
            };
            let _ = server.send_to(&answer.raw, from).await;
        }
    });
    let err = allocate_error(&client).await;
    answering.abort();
    client.close().await.unwrap();
    assert_ne!(err, Error::ErrAllRetransmissionsFailed, "{err}");
}
