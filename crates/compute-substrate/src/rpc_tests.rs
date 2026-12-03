//! Exercise tonic's actual gRPC framing/metadata/status over an in-memory HTTP/2
//! connection. No network, DNS, server reflection or live bearer credentials.
use super::*;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Request, Response,
    body::{Bytes, Frame, Incoming},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::convert::Infallible;

#[tokio::test]
async fn grpc_sends_the_api_credential_and_preserves_status_trailers() {
    for code in [0, 7, 14] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api");
        tokio::fs::write(&path, "control-only-fixture-token")
            .await
            .unwrap();
        let config: Config = serde_json::from_value(serde_json::json!({
            "api_url":"http://fixture.invalid", "gateway_url":"https://actors.invalid", "allow_http":true,
            "atespace":"bruh", "template":"dev", "api_token_file":path, "sandbox_token_file":dir.path().join("not-read-by-control")
        })).unwrap();
        let (io, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(move |request: Request<Incoming>| async move {
                        assert_eq!(request.uri().path(), "/ateapi.Control/GetActor");
                        assert_eq!(
                            request.headers()["authorization"],
                            "Bearer control-only-fixture-token"
                        );
                        assert!(request.headers().get("ate-target-actor").is_none());
                        assert!(request.headers().get("grpc-timeout").is_some());
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let expected = crate::tests::golden("get_actor");
                        assert_eq!(body[0], 0);
                        assert_eq!(
                            u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize,
                            expected.len()
                        );
                        assert_eq!(&body[5..], expected);
                        let mut frames = Vec::new();
                        if code == 0 {
                            let response = crate::tests::golden("actor");
                            let mut framed = vec![0];
                            framed.extend_from_slice(&(response.len() as u32).to_be_bytes());
                            framed.extend_from_slice(&response);
                            frames.push(Ok::<_, Infallible>(Frame::data(Bytes::from(framed))));
                        }
                        let mut trailers = hyper::HeaderMap::new();
                        trailers.insert("grpc-status", code.to_string().parse().unwrap());
                        trailers.insert("grpc-message", "fixture".parse().unwrap());
                        frames.push(Ok(Frame::trailers(trailers)));
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header("content-type", "application/grpc")
                                .body(StreamBody::new(futures_util::stream::iter(frames)))
                                .unwrap(),
                        )
                    }),
                )
                .await
        });
        let mut io = Some(io);
        let channel = Endpoint::from_static("http://fixture.invalid")
            .connect_with_connector(tower::service_fn(move |_| {
                std::future::ready(
                    io.take()
                        .map(TokioIo::new)
                        .ok_or_else(|| std::io::Error::other("fixture connection used")),
                )
            }))
            .await
            .unwrap();
        let remote = Remote::new(config);
        remote.channel.set(channel).unwrap();
        let response = remote
            .call("GetActor", crate::tests::golden("get_actor"))
            .await;
        if code == 0 {
            assert_eq!(response.unwrap(), crate::tests::golden("actor"));
        } else {
            assert!(is_code(&response.unwrap_err(), tonic::Code::from_i32(code)));
        }
        drop(remote);
        server.abort();
        let _ = server.await;
    }
}
