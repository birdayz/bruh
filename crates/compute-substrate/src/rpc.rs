//! Real gRPC framing/status handling, with an injectable byte-level transport
//! for offline API fixtures. No CLI, shell, Kubernetes client or automatic retries.
use crate::{Config, config};
use anyhow::{Context, Result};
use prost::bytes::{Buf, BufMut};
use std::sync::Arc;
use tonic::{
    Status,
    codec::{Codec, Decoder, Encoder},
    transport::{Channel, ClientTlsConfig, Endpoint},
};

#[async_trait::async_trait]
pub(crate) trait Rpc: Send + Sync {
    async fn call(&self, method: &'static str, payload: Vec<u8>) -> Result<Vec<u8>>;
}
pub(crate) struct Remote {
    config: Config,
    channel: tokio::sync::OnceCell<Channel>,
}
impl Remote {
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            config,
            channel: Default::default(),
        })
    }
    async fn channel(&self) -> Result<Channel> {
        Ok(self
            .channel
            .get_or_try_init(|| async {
                let url = url::Url::parse(&self.config.api_url)?;
                let mut endpoint = Endpoint::from_shared(url.to_string())?
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .timeout(self.config.timeout());
                if url.scheme() == "https" {
                    let mut tls = ClientTlsConfig::new().with_webpki_roots();
                    if let Some(path) = &self.config.ca_file {
                        tls = tls.ca_certificate(tonic::transport::Certificate::from_pem(
                            tokio::fs::read(path).await?,
                        ));
                    }
                    endpoint = endpoint.tls_config(tls)?;
                }
                endpoint.connect().await.context("connect to Substrate API")
            })
            .await?
            .clone())
    }
}
#[async_trait::async_trait]
impl Rpc for Remote {
    async fn call(&self, method: &'static str, payload: Vec<u8>) -> Result<Vec<u8>> {
        let mut grpc = tonic::client::Grpc::new(self.channel().await?)
            .max_decoding_message_size(4 * 1024 * 1024);
        grpc.ready().await.context("Substrate API unavailable")?;
        let mut request = tonic::Request::new(payload);
        let bearer = config::token(&self.config.api_token_file).await?;
        let mut header = format!("Bearer {bearer}")
            .parse::<tonic::metadata::MetadataValue<_>>()
            .context("invalid API credential")?;
        header.set_sensitive(true);
        request.metadata_mut().insert("authorization", header);
        request.set_timeout(self.config.timeout());
        let path = format!("/ateapi.Control/{method}").parse()?;
        Ok(grpc.unary(request, path, BytesCodec).await?.into_inner())
    }
}
struct BytesCodec;
struct BytesEncoder;
struct BytesDecoder;
impl Codec for BytesCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = BytesEncoder;
    type Decoder = BytesDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        BytesEncoder
    }
    fn decoder(&mut self) -> Self::Decoder {
        BytesDecoder
    }
}
impl Encoder for BytesEncoder {
    type Item = Vec<u8>;
    type Error = Status;
    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Status> {
        dst.put_slice(&item);
        Ok(())
    }
}
impl Decoder for BytesDecoder {
    type Item = Vec<u8>;
    type Error = Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Status> {
        Ok(Some(src.copy_to_bytes(src.remaining()).to_vec()))
    }
}
pub(crate) fn is_code(error: &anyhow::Error, code: tonic::Code) -> bool {
    error
        .downcast_ref::<Status>()
        .is_some_and(|status| status.code() == code)
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
