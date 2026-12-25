//! Roomler patch (#2781): an allocation no server answers says so.

use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

use super::*;

async fn asks(server: SocketAddr) -> Client {
    asks_over(server, Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())).await
}

async fn asks_over(server: SocketAddr, conn: Arc<dyn Conn + Send + Sync>) -> Client {
    let client = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: server.to_string(),
        username: "user".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        // Seven tries inside 1.3 s, not the 7.8 s of the default.
        rto_in_ms: 10,
        conn,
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

/// A server that asked for the credentials and then fell silent was reached:
/// that is not a server nobody hears.
#[tokio::test]
async fn a_silence_after_the_first_answer_is_not_read_as_no_answer() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = asks(server.local_addr().unwrap()).await;
    let answering = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = server.recv_from(&mut buf).await {
            let mut request = Message::new();
            request.raw = buf[..n].to_vec();
            // Only the first request carries no username.
            if request.decode().is_err() || request.contains(ATTR_USERNAME) {
                continue;
            }
            let answer = {
                let setters: Vec<Box<dyn Setter>> = vec![
                    Box::new(request),
                    Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                    Box::new(ErrorCodeAttribute {
                        code: CODE_UNAUTHORIZED,
                        reason: vec![],
                    }),
                    Box::new(Nonce::new(ATTR_NONCE, "nonce".to_owned())),
                    Box::new(Realm::new(ATTR_REALM, "realm".to_owned())),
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
    assert!(matches!(err, Error::Other(_)), "{err:?}");
    assert!(err.to_string().contains("after its first answer"), "{err}");
}

/// A host whose route is gone for a moment: the first datagram is lost on the
/// way, and the host's own stack refuses the second.
struct OneRefusedResend {
    udp: UdpSocket,
    sends: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Conn for OneRefusedResend {
    async fn connect(&self, _: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(())
    }
    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        Ok(self.udp.recv(buf).await?)
    }
    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        Ok(self.udp.recv_from(buf).await?)
    }
    async fn send(&self, _: &[u8]) -> std::result::Result<usize, util::Error> {
        unreachable!("the client names the server")
    }
    async fn send_to(
        &self,
        buf: &[u8],
        _: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        match self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Ok(buf.len()),
            _ => Err(std::io::Error::from(std::io::ErrorKind::NetworkUnreachable).into()),
        }
    }
    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(self.udp.local_addr()?)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// One resend this host refuses is this host's word, never a silent server's:
/// the allocation ends with the send's own error.
#[tokio::test]
async fn a_resend_this_host_refuses_is_not_read_as_no_answer() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let conn = Arc::new(OneRefusedResend {
        udp: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        sends: Default::default(),
    });
    let client = asks_over(silent.local_addr().unwrap(), conn.clone()).await;
    let err = allocate_error(&client).await;
    client.close().await.unwrap();
    assert_eq!(conn.sends.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(matches!(err, Error::Util(_)), "{err:?}");
}
