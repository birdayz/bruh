//! `Connect`: a TCP connection opened from inside the sandbox, its bytes
//! carried in both directions. A task owns the socket and the call's
//! [`Active`], so the call counts until the socket is closed.
use super::gate::{Active, Gate};
use bruh_sandbox_api::pb::{
    self,
    __buffa::oneof::{connect_request::Part as In, connect_response::Part as Out},
};
use connectrpc::{ConnectError, InboundStream};
use futures_util::StreamExt;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK: usize = 32 * 1024;

pub(super) type Responses = mpsc::Receiver<Result<pb::ConnectResponse, ConnectError>>;

fn response(part: Out) -> pb::ConnectResponse {
    pb::ConnectResponse {
        part: Some(part),
        ..Default::default()
    }
}

/// Reads `start`, connects, and hands the connection to a relay task.
pub(super) async fn open(
    mut requests: InboundStream<pb::ConnectRequest>,
    gate: Arc<Gate>,
    active: Active,
) -> Result<Responses, ConnectError> {
    let start = match requests.next().await {
        Some(Ok(request)) => match request.to_owned_message().part {
            Some(In::Start(start)) => *start,
            _ => {
                return Err(ConnectError::invalid_argument(
                    "the first Connect request must carry start",
                ));
            }
        },
        Some(Err(e)) => return Err(e),
        None => return Err(ConnectError::invalid_argument("Connect without start")),
    };
    let port = u16::try_from(start.port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| ConnectError::invalid_argument("port must be 1..=65535"))?;
    let address = if start.host.is_empty() {
        format!("loopback:{port}")
    } else {
        format!("{}:{port}", start.host)
    };
    // The entire fallback sequence shares the original connection deadline.
    let stream =
        match tokio::time::timeout(CONNECT_TIMEOUT, connect_target(&start.host, port)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                return Err(ConnectError::unavailable(format!(
                    "connect to {address}: {e}"
                )));
            }
            Err(_) => {
                return Err(ConnectError::unavailable(format!(
                    "connect to {address}: timed out"
                )));
            }
        };
    let _ = stream.set_nodelay(true);
    let (tx, rx) = mpsc::channel(8);
    // Cannot fail: the channel is new.
    let _ = tx.try_send(Ok(response(Out::Connected(Box::default()))));
    tokio::spawn(relay(stream, requests, tx, gate, active));
    Ok(rx)
}

/// Default forwarding is loopback-only, without DNS. Explicit destinations
/// retain TcpStream's normal resolution and never get a loopback fallback.
async fn connect_target(host: &str, port: u16) -> std::io::Result<TcpStream> {
    if !host.is_empty() {
        return TcpStream::connect((host, port)).await;
    }
    match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Ok(stream) => Ok(stream),
        Err(_) => TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await,
    }
}

async fn relay(
    stream: TcpStream,
    mut requests: InboundStream<pb::ConnectRequest>,
    responses: mpsc::Sender<Result<pb::ConnectResponse, ConnectError>>,
    gate: Arc<Gate>,
    active: Active,
) {
    let (mut reader, mut writer) = stream.into_split();
    // Peer to client. Ends at the peer's EOF, which ends the call.
    let download = async {
        let mut buf = vec![0; CHUNK];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    if responses
                        .send(Ok(response(Out::Data(buf[..n].to_vec()))))
                        .await
                        .is_err()
                    {
                        return Err(None);
                    }
                }
                Err(e) => {
                    return Err(Some(ConnectError::unavailable(format!(
                        "connection lost: {e}"
                    ))));
                }
            }
        }
    };
    // Client to peer. A half-closed request stream shuts down our write side
    // and then waits; the call goes on until the peer closes.
    let upload = async {
        loop {
            match requests.next().await {
                None => {
                    let _ = writer.shutdown().await;
                    return std::future::pending().await;
                }
                Some(Err(_)) => return Err(None),
                Some(Ok(request)) => match request.to_owned_message().part {
                    Some(In::Data(data)) => {
                        if let Err(e) = writer.write_all(&data).await {
                            return Err(Some(ConnectError::unavailable(format!(
                                "connection lost: {e}"
                            ))));
                        }
                    }
                    Some(In::Start(_)) => {
                        return Err(Some(ConnectError::invalid_argument(
                            "start may only be the first request",
                        )));
                    }
                    None => {}
                },
            }
        }
    };
    let end: Result<(), Option<ConnectError>> = tokio::select! {
        biased;
        _ = responses.closed() => Err(None),
        _ = gate.stopped() => Err(Some(ConnectError::unavailable("the guest is shutting down"))),
        end = upload => end,
        end = download => end,
    };
    // Close the socket before the call stops counting.
    drop(reader);
    drop(writer);
    drop(active);
    if let Err(Some(error)) = end {
        let _ = responses.send(Err(error)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_default_prefers_ipv4_when_both_loopbacks_listen() {
        let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = ipv4.local_addr().unwrap().port();
        let _ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, port))
            .await
            .unwrap();
        let stream = connect_target("", port).await.unwrap();
        assert!(stream.peer_addr().unwrap().is_ipv4());
    }

    #[tokio::test]
    async fn connect_default_reaches_ipv6_but_explicit_ipv4_does_not_fallback() {
        let ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let port = ipv6.local_addr().unwrap().port();
        let stream = connect_target("", port).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), ipv6.local_addr().unwrap());
        assert!(connect_target("127.0.0.1", port).await.is_err());
        assert!(
            connect_target("::1", port)
                .await
                .unwrap()
                .peer_addr()
                .unwrap()
                .is_ipv6()
        );
    }
}
