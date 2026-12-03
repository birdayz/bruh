//! HTTP compression for Connect server streams (`Watch`).
//!
//! Browsers decode `Content-Encoding` natively but connect-web cannot decode
//! Connect's per-message compression, and tower-http's compression does not
//! flush per frame. So one encoder lives for the whole stream, and every frame
//! the inner body yields is written, flushed and sent at once: compression never
//! holds back an update or a heartbeat, and the context carries across frames.
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use bytes::Bytes;
use http_body::Frame;
use std::{
    io::Write,
    pin::Pin,
    task::{Context, Poll, ready},
};

/// brotli quality and window: ~30 MB/s and 6x on an 8 MB snapshot, beating
/// zstd 3 (5x); quality 6 gains little for more time, 9+ costs seconds.
const BROTLI_QUALITY: u32 = 5;
const BROTLI_LGWIN: u32 = 22;
const ZSTD_LEVEL: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coding {
    Br,
    Zstd,
    Gzip,
}

impl Coding {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Coding::Br => "br",
            Coding::Zstd => "zstd",
            Coding::Gzip => "gzip",
        }
    }
}

/// The preferred coding `Accept-Encoding` allows: brotli, then zstd, then gzip.
pub(crate) fn negotiate(headers: &HeaderMap) -> Option<Coding> {
    negotiate_from(headers, &[Coding::Br, Coding::Zstd, Coding::Gzip])
}

/// The first of `offered` that `Accept-Encoding` allows.
fn negotiate_from(headers: &HeaderMap, offered: &[Coding]) -> Option<Coding> {
    let mut star = None;
    let mut explicit: [Option<bool>; 3] = [None; 3];
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else { continue };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let allowed = parts
                .filter_map(|p| p.trim().strip_prefix("q=").or(p.trim().strip_prefix("Q=")))
                .next()
                .map(|q| q.trim().parse::<f32>().map(|q| q > 0.0).unwrap_or(false))
                .unwrap_or(true);
            let slot = match name.as_str() {
                "br" => 0,
                "zstd" => 1,
                "gzip" | "x-gzip" => 2,
                "*" => {
                    star = Some(allowed);
                    continue;
                }
                _ => continue,
            };
            explicit[slot] = Some(allowed);
        }
    }
    let allowed = |coding: Coding| {
        let slot = match coding {
            Coding::Br => 0,
            Coding::Zstd => 1,
            Coding::Gzip => 2,
        };
        explicit[slot].or(star).unwrap_or(false)
    };
    offered.iter().copied().find(|&coding| allowed(coding))
}

/// Embedded files are compressed once, on first request, and kept: a page
/// load would otherwise gzip every script again, and plain HTTP browsers that
/// send no `br` get gzip instead.
pub(crate) mod assets {
    use super::{Coding, negotiate_from};
    use axum::http::HeaderMap;
    use bytes::Bytes;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::{Arc, LazyLock, Mutex};
    use tokio::sync::OnceCell;

    /// Smaller files are sent as they are.
    const MIN_BYTES: usize = 1024;
    /// Once per file per process: worth more time than a stream's frames get.
    const BROTLI_QUALITY: u32 = 9;

    type Cell = Arc<OnceCell<Option<Bytes>>>;
    static CACHE: LazyLock<Mutex<HashMap<(&'static str, &'static str), Cell>>> =
        LazyLock::new(Default::default);

    /// Whether a file of this type is worth compressing.
    pub(crate) fn compressible(path: &str) -> bool {
        [
            ".js", ".css", ".html", ".svg", ".json", ".txt", ".mjs", ".map",
        ]
        .iter()
        .any(|ext| path.ends_with(ext))
    }

    /// `contents` encoded in a coding `headers` accept, and that coding;
    /// `None` to send it as it is.
    pub(crate) async fn encoded(
        path: &'static str,
        contents: &'static [u8],
        headers: &HeaderMap,
    ) -> Option<(Coding, Bytes)> {
        if contents.len() < MIN_BYTES || !compressible(path) {
            return None;
        }
        let coding = negotiate_from(headers, &[Coding::Br, Coding::Gzip])?;
        let cell = CACHE
            .lock()
            .unwrap()
            .entry((path, coding.name()))
            .or_default()
            .clone();
        let bytes = cell
            .get_or_init(|| async move {
                tokio::task::spawn_blocking(move || compress(contents, coding))
                    .await
                    .ok()
                    .flatten()
            })
            .await
            .clone()?;
        Some((coding, bytes))
    }

    fn compress(contents: &[u8], coding: Coding) -> Option<Bytes> {
        let out = match coding {
            Coding::Br => {
                let mut writer =
                    brotli::CompressorWriter::new(Vec::new(), 64 * 1024, BROTLI_QUALITY, 22);
                writer.write_all(contents).ok()?;
                writer.into_inner()
            }
            Coding::Gzip => {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
                encoder.write_all(contents).ok()?;
                encoder.finish().ok()?
            }
            Coding::Zstd => return None,
        };
        // Already compressed formats do not shrink; send those as they are.
        (out.len() < contents.len()).then(|| Bytes::from(out))
    }
}

/// Middleware for `/rpc`: compresses streaming Connect responses that are not
/// already encoded. Unary responses are Connect's own business.
pub(crate) async fn layer(request: Request, next: Next) -> Response {
    let coding = negotiate(request.headers());
    let mut response = next.run(request).await;
    let Some(coding) = coding else {
        return response;
    };
    let headers = response.headers();
    let streaming = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/connect+"));
    if !streaming || headers.contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let Ok(encoder) = Encoder::new(coding) else {
        return response;
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static(coding.name()),
    );
    headers.remove(header::CONTENT_LENGTH);
    headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    response.map(|inner| {
        Body::new(Compressed {
            inner,
            state: State::Streaming(encoder),
        })
    })
}

enum Encoder {
    Br(Box<brotli::CompressorWriter<Vec<u8>>>),
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
}

impl Encoder {
    fn new(coding: Coding) -> std::io::Result<Self> {
        Ok(match coding {
            Coding::Br => Encoder::Br(Box::new(brotli::CompressorWriter::new(
                Vec::new(),
                64 * 1024,
                BROTLI_QUALITY,
                BROTLI_LGWIN,
            ))),
            Coding::Zstd => {
                Encoder::Zstd(zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?)
            }
            Coding::Gzip => Encoder::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
        })
    }
    /// Compresses `data` and flushes: the result decodes to everything so far.
    fn chunk(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        let out = match self {
            Encoder::Br(e) => {
                e.write_all(data)?;
                e.flush()?;
                e.get_mut()
            }
            Encoder::Zstd(e) => {
                e.write_all(data)?;
                e.flush()?;
                e.get_mut()
            }
            Encoder::Gzip(e) => {
                e.write_all(data)?;
                e.flush()?;
                e.get_mut()
            }
        };
        Ok(std::mem::take(out))
    }
    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Encoder::Br(e) => Ok(e.into_inner()),
            Encoder::Zstd(e) => e.finish(),
            Encoder::Gzip(e) => e.finish(),
        }
    }
}

/// The inner body, compressed frame by frame.
struct Compressed {
    inner: Body,
    state: State,
}

enum State {
    Streaming(Encoder),
    /// The encoder's tail is out; the inner body's trailers follow.
    Trailers(HeaderMap),
    Done,
}

impl http_body::Body for Compressed {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        loop {
            let encoder = match std::mem::replace(&mut this.state, State::Done) {
                State::Done => return Poll::Ready(None),
                State::Trailers(trailers) => {
                    return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                }
                State::Streaming(encoder) => encoder,
            };
            this.state = State::Streaming(encoder);
            let polled = ready!(Pin::new(&mut this.inner).poll_frame(cx));
            let State::Streaming(encoder) = &mut this.state else {
                unreachable!()
            };
            let out = match polled {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => encoder.chunk(&data),
                    Err(frame) => {
                        let State::Streaming(encoder) =
                            std::mem::replace(&mut this.state, State::Done)
                        else {
                            unreachable!()
                        };
                        if let Ok(trailers) = frame.into_trailers() {
                            this.state = State::Trailers(trailers);
                        }
                        encoder.finish()
                    }
                },
                Some(Err(error)) => {
                    this.state = State::Done;
                    return Poll::Ready(Some(Err(error)));
                }
                None => {
                    let State::Streaming(encoder) = std::mem::replace(&mut this.state, State::Done)
                    else {
                        unreachable!()
                    };
                    encoder.finish()
                }
            };
            match out {
                Ok(bytes) if bytes.is_empty() => continue,
                Ok(bytes) => return Poll::Ready(Some(Ok(Frame::data(Bytes::from(bytes))))),
                Err(error) => {
                    this.state = State::Done;
                    return Poll::Ready(Some(Err(axum::Error::new(error))));
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.state, State::Done)
    }
}
