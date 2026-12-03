///Shorthand for `OwnedView<ExecRequestView<'static>>`.
pub type OwnedExecRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ExecRequestView<'static>,
>;
///Shorthand for `OwnedView<ExecResponseView<'static>>`.
pub type OwnedExecResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ExecResponseView<'static>,
>;
///Shorthand for `OwnedView<RunRequestView<'static>>`.
pub type OwnedRunRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::RunRequestView<'static>,
>;
///Shorthand for `OwnedView<RunResponseView<'static>>`.
pub type OwnedRunResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::RunResponseView<'static>,
>;
///Shorthand for `OwnedView<ReadFileRequestView<'static>>`.
pub type OwnedReadFileRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileRequestView<'static>,
>;
///Shorthand for `OwnedView<ReadFileResponseView<'static>>`.
pub type OwnedReadFileResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileResponseView<'static>,
>;
///Shorthand for `OwnedView<WriteFileRequestView<'static>>`.
pub type OwnedWriteFileRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileRequestView<'static>,
>;
///Shorthand for `OwnedView<WriteFileResponseView<'static>>`.
pub type OwnedWriteFileResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileResponseView<'static>,
>;
///Shorthand for `OwnedView<MakeDirectoryRequestView<'static>>`.
pub type OwnedMakeDirectoryRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryRequestView<'static>,
>;
///Shorthand for `OwnedView<MakeDirectoryResponseView<'static>>`.
pub type OwnedMakeDirectoryResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryResponseView<'static>,
>;
///Shorthand for `OwnedView<ConnectRequestView<'static>>`.
pub type OwnedConnectRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ConnectRequestView<'static>,
>;
///Shorthand for `OwnedView<ConnectResponseView<'static>>`.
pub type OwnedConnectResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ConnectResponseView<'static>,
>;
///Shorthand for `OwnedView<GetGuestRequestView<'static>>`.
pub type OwnedGetGuestRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestRequestView<'static>,
>;
///Shorthand for `OwnedView<GetGuestResponseView<'static>>`.
pub type OwnedGetGuestResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestResponseView<'static>,
>;
///Shorthand for `OwnedView<HoldRequestView<'static>>`.
pub type OwnedHoldRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::HoldRequestView<'static>,
>;
///Shorthand for `OwnedView<HoldResponseView<'static>>`.
pub type OwnedHoldResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::HoldResponseView<'static>,
>;
///Shorthand for `OwnedView<ReleaseRequestView<'static>>`.
pub type OwnedReleaseRequestView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseRequestView<'static>,
>;
///Shorthand for `OwnedView<ReleaseResponseView<'static>>`.
pub type OwnedReleaseResponseView = ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseResponseView<'static>,
>;
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ExecResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::ExecResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ExecResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ExecResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::RunResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::RunResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::RunResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::RunResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ReadFileResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ReadFileResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::WriteFileResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::WriteFileResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::MakeDirectoryResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::MakeDirectoryResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ConnectResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::ConnectResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ConnectResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ConnectResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::GetGuestResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::GetGuestResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::HoldResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::HoldResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::HoldResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::HoldResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ReleaseResponse>
for crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseResponseView<'_> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self, codec)
    }
}
impl ::connectrpc::Encodable<crate::proto::bruh::sandbox::v1::ReleaseResponse>
for ::buffa::view::OwnedView<
    crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseResponseView<'static>,
> {
    fn encode(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::buffa::bytes::Bytes, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body(self.reborrow(), codec)
    }
    /// An `OwnedView` still holds the buffer it was decoded from, so
    /// its large fields can be handed to the response body by
    /// reference count instead of copied. The bare view impl above
    /// cannot do this: it has borrows but no buffer to name.
    fn encode_segments(
        &self,
        codec: ::connectrpc::CodecFormat,
    ) -> ::std::result::Result<::connectrpc::EncodedBody, ::connectrpc::ConnectError> {
        ::connectrpc::__codegen::encode_view_body_segments(
            self.reborrow(),
            self.bytes(),
            codec,
        )
    }
}
/// Full service name for this service.
pub const GUEST_SERVICE_SERVICE_NAME: &str = "bruh.sandbox.v1.GuestService";
/// Static [`Spec`](::connectrpc::Spec) for the `Exec` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_EXEC_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/Exec",
        ::connectrpc::StreamType::BidiStream,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `Run` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_RUN_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/Run",
        ::connectrpc::StreamType::ServerStream,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `ReadFile` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_READ_FILE_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/ReadFile",
        ::connectrpc::StreamType::ServerStream,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `WriteFile` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_WRITE_FILE_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/WriteFile",
        ::connectrpc::StreamType::ClientStream,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `MakeDirectory` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_MAKE_DIRECTORY_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/MakeDirectory",
        ::connectrpc::StreamType::Unary,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `Connect` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_CONNECT_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/Connect",
        ::connectrpc::StreamType::BidiStream,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `GetGuest` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_GET_GUEST_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/GetGuest",
        ::connectrpc::StreamType::Unary,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `Hold` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_HOLD_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/Hold",
        ::connectrpc::StreamType::Unary,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// Static [`Spec`](::connectrpc::Spec) for the `Release` RPC, as seen by the server; the generated client passes it with [`origin`](::connectrpc::Spec::origin) `Client` (compare across sides with [`Spec::same_method`](::connectrpc::Spec::same_method)).
pub const GUEST_SERVICE_RELEASE_SPEC: ::connectrpc::Spec = ::connectrpc::Spec::server(
        "/bruh.sandbox.v1.GuestService/Release",
        ::connectrpc::StreamType::Unary,
    )
    .with_idempotency_level(::connectrpc::IdempotencyLevel::Unknown);
/// The service a sandbox's guest daemon, bruh-sandbox-guestd, serves inside the
/// sandbox on /run/bruh/guest.sock.
///
/// A host serves the same service as a proxy: a call carrying the
/// `bruh-sandbox-id` header (a sandbox ID or name) is admitted against that
/// sandbox's host-side fence and forwarded to its guest. The proxy refuses with
/// invalid_argument (missing or invalid bruh-sandbox-id), not_found (unknown
/// sandbox), failed_precondition (not running, or fenced by a lifecycle
/// operation) and resource_exhausted (too many calls to that sandbox). Hold and
/// Release are not proxied (permission_denied); the host owns that fence.
///
/// Paths are absolute paths inside the sandbox. Processes run as the guest's
/// unprivileged user.
///
/// # Implementing handlers
///
/// Implement methods with plain `async fn`; the returned future satisfies
/// the `Send` bound automatically.
///
/// **Unary and server-streaming requests** arrive as
/// [`ServiceRequest<'_, Req>`](::connectrpc::ServiceRequest): a zero-copy
/// view of the request plus its body, valid for the duration of the call.
/// Fields are read directly (`request.name` is a `&str` into the decoded
/// buffer) and the borrow may be held across `.await` points. Anything
/// that must outlive the call — `tokio::spawn`, channels, server state,
/// or data captured by a returned response stream — takes owned data:
/// call `request.to_owned_message()` (or copy the specific fields)
/// first.
///
/// **Client-streaming and bidi requests** arrive as
/// [`InboundStream<Req>`](::connectrpc::InboundStream) — a
/// `ServiceStream` of [`StreamMessage`](::connectrpc::StreamMessage)s.
/// Each item owns its decoded buffer and is `Send + 'static`, so items
/// can be buffered or moved into spawned tasks; read fields zero-copy
/// through the generated accessor methods (`item.name()`) or `.view()`,
/// convert with `.to_owned_message()`, or yield an item back unchanged —
/// `StreamMessage<M>` implements `Encodable<M>`.
///
/// Request types resolved through `extern_path` (e.g. well-known types
/// from another crate) use the same wrappers; the crate that owns the
/// type must be generated with buffa ≥ 0.9.0 and views enabled so the
/// backing `HasMessageView` impl exists.
///
/// The `impl Encodable<Out>` return bound accepts the owned `Out`, the
/// generated `OutView<'_>` / `OwnedOutView`,
/// [`MaybeBorrowed`](::connectrpc::MaybeBorrowed), or
/// [`PreEncoded`](::connectrpc::PreEncoded) for handlers that encode a
/// non-`'static` view internally and pass the bytes across the handler
/// boundary. View bodies are not emitted for output types mapped via
/// `extern_path` (the impl would be an orphan); return owned for
/// WKT/extern outputs.
///
/// Server-streaming and bidi-streaming methods return
/// `ServiceStream<impl Encodable<Out> + Send + use<Self>>`. The
/// `use<Self>` precise-capturing clause excludes `&self`'s lifetime and
/// the request's lifetime (unary methods use `use<'a, Self>` and may
/// borrow from `&self`), so stream items must be `'static` and cannot
/// borrow from the request. To stream view-encoded data, encode each
/// item inside the stream body and yield
/// [`PreEncoded`](::connectrpc::PreEncoded) — see its `# Streaming
/// example` doc.
#[allow(clippy::type_complexity)]
pub trait GuestService: Send + Sync + 'static {
    /// Run a process interactively. The first request must carry `start`; later
    /// requests carry stdin, terminal resizes and signals. Half-closing the
    /// request stream closes the process's stdin. Responses are process events,
    /// ending with `exited`, which comes once the process has exited and its
    /// stdout and stderr have reached their end. Cancelling the call, its timeout
    /// or a failure kills the process group; under a terminal, every process in
    /// the process's session, whose job-control jobs may each have a process
    /// group of their own. A process that exits on its own releases its group
    /// (or session): background processes it left behind keep running. A
    /// background process that keeps stdout or stderr open keeps the call open
    /// too, until it closes them or the timeout kills it, so background work
    /// redirects its output.
    /// Needs HTTP/2 (gRPC, or the Connect protocol over HTTP/2).
    ///
    /// Each `requests` item is a [`StreamMessage`](::connectrpc::StreamMessage):
    /// it owns its buffer, is `Send + 'static`, and exposes zero-copy
    /// accessor methods (`item.name()`), `.view()`, and
    /// `.to_owned_message()`.
    fn exec(
        &self,
        ctx: ::connectrpc::RequestContext,
        requests: ::connectrpc::InboundStream<
            crate::proto::bruh::sandbox::v1::ExecRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            ::connectrpc::ServiceStream<
                impl ::connectrpc::Encodable<
                    crate::proto::bruh::sandbox::v1::ExecResponse,
                > + Send + use<Self>,
            >,
        >,
    > + Send;
    /// Run a process whose stdin is given up front. The same events as Exec;
    /// works over HTTP/1.1. A terminal is not available.
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call (until the response stream is returned);
    /// message fields are read directly on it (zero-copy). Data the
    /// returned stream needs must be copied out or converted via
    /// `.to_owned_message()`.
    fn run(
        &self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::RunRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            ::connectrpc::ServiceStream<
                impl ::connectrpc::Encodable<
                    crate::proto::bruh::sandbox::v1::RunResponse,
                > + Send + use<Self>,
            >,
        >,
    > + Send;
    /// Read a file as a stream of chunks.
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call (until the response stream is returned);
    /// message fields are read directly on it (zero-copy). Data the
    /// returned stream needs must be copied out or converted via
    /// `.to_owned_message()`.
    fn read_file(
        &self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::ReadFileRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            ::connectrpc::ServiceStream<
                impl ::connectrpc::Encodable<
                    crate::proto::bruh::sandbox::v1::ReadFileResponse,
                > + Send + use<Self>,
            >,
        >,
    > + Send;
    /// Write a file: the first request carries the header, later ones the data.
    /// Symlinks at the end of the path are followed, as by open(2): a write to a
    /// link writes its target, and a dangling link creates its target. Unless
    /// appending, the file is replaced atomically when the stream completes, by
    /// a new file (other hard links keep the old contents); a cancelled or
    /// failed write leaves it unchanged. An existing file that is writable in a
    /// directory that is not is instead overwritten in place once the stream
    /// completes: a cancelled write still leaves it unchanged, but the overwrite
    /// is not atomic, and other hard links see it.
    ///
    /// `'a` lets the response body borrow from `&self` (e.g. server-resident state).
    ///
    /// Each `requests` item is a [`StreamMessage`](::connectrpc::StreamMessage):
    /// it owns its buffer, is `Send + 'static`, and exposes zero-copy
    /// accessor methods (`item.name()`), `.view()`, and
    /// `.to_owned_message()`.
    fn write_file<'a>(
        &'a self,
        ctx: ::connectrpc::RequestContext,
        requests: ::connectrpc::InboundStream<
            crate::proto::bruh::sandbox::v1::WriteFileRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            impl ::connectrpc::Encodable<
                crate::proto::bruh::sandbox::v1::WriteFileResponse,
            > + Send + use<'a, Self>,
        >,
    > + Send;
    /// Create a directory.
    ///
    /// `'a` lets the response body borrow from `&self` (e.g. server-resident state).
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call; message fields are read directly on it
    /// (zero-copy). The response cannot borrow from `request` — use
    /// `.to_owned_message()` (or copy the specific fields) for anything
    /// returned, stored, or moved into `tokio::spawn`.
    fn make_directory<'a>(
        &'a self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            impl ::connectrpc::Encodable<
                crate::proto::bruh::sandbox::v1::MakeDirectoryResponse,
            > + Send + use<'a, Self>,
        >,
    > + Send;
    /// Open a TCP connection from inside the sandbox, for port forwarding. The
    /// first request carries `start`; later ones carry bytes to send. The first
    /// response is `connected`; later ones carry bytes received. Half-closing the
    /// request stream shuts down the connection's write side; the response stream
    /// ends when the peer closes. A refused or unreachable address fails with
    /// `unavailable`. Needs HTTP/2.
    ///
    /// Each `requests` item is a [`StreamMessage`](::connectrpc::StreamMessage):
    /// it owns its buffer, is `Send + 'static`, and exposes zero-copy
    /// accessor methods (`item.name()`), `.view()`, and
    /// `.to_owned_message()`.
    fn connect(
        &self,
        ctx: ::connectrpc::RequestContext,
        requests: ::connectrpc::InboundStream<
            crate::proto::bruh::sandbox::v1::ConnectRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            ::connectrpc::ServiceStream<
                impl ::connectrpc::Encodable<
                    crate::proto::bruh::sandbox::v1::ConnectResponse,
                > + Send + use<Self>,
            >,
        >,
    > + Send;
    /// Version, active calls and the drain fence.
    ///
    /// `'a` lets the response body borrow from `&self` (e.g. server-resident state).
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call; message fields are read directly on it
    /// (zero-copy). The response cannot borrow from `request` — use
    /// `.to_owned_message()` (or copy the specific fields) for anything
    /// returned, stored, or moved into `tokio::spawn`.
    fn get_guest<'a>(
        &'a self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::GetGuestRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            impl ::connectrpc::Encodable<
                crate::proto::bruh::sandbox::v1::GetGuestResponse,
            > + Send + use<'a, Self>,
        >,
    > + Send;
    /// Close the guest to new work. Succeeds only when no other call is active
    /// and every finished call's cleanup is complete: a cancelled or timed-out
    /// call's process group (under a terminal, its session) is dead and its
    /// blocking file work has returned.
    /// Processes released by a call that exited on its own do not count. Fails with `unavailable` while
    /// calls are active, `failed_precondition` while held by another token.
    /// Repeating a hold with the held token succeeds.
    ///
    /// `'a` lets the response body borrow from `&self` (e.g. server-resident state).
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call; message fields are read directly on it
    /// (zero-copy). The response cannot borrow from `request` — use
    /// `.to_owned_message()` (or copy the specific fields) for anything
    /// returned, stored, or moved into `tokio::spawn`.
    fn hold<'a>(
        &'a self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::HoldRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            impl ::connectrpc::Encodable<
                crate::proto::bruh::sandbox::v1::HoldResponse,
            > + Send + use<'a, Self>,
        >,
    > + Send;
    /// Reopen the guest. Releasing an unheld guest succeeds; releasing with a
    /// different token fails with `failed_precondition`.
    ///
    /// `'a` lets the response body borrow from `&self` (e.g. server-resident state).
    ///
    /// `request` is borrowed from the request body and is valid for the
    /// duration of the call; message fields are read directly on it
    /// (zero-copy). The response cannot borrow from `request` — use
    /// `.to_owned_message()` (or copy the specific fields) for anything
    /// returned, stored, or moved into `tokio::spawn`.
    fn release<'a>(
        &'a self,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::ServiceRequest<
            '_,
            crate::proto::bruh::sandbox::v1::ReleaseRequest,
        >,
    ) -> impl ::std::future::Future<
        Output = ::connectrpc::ServiceResult<
            impl ::connectrpc::Encodable<
                crate::proto::bruh::sandbox::v1::ReleaseResponse,
            > + Send + use<'a, Self>,
        >,
    > + Send;
}
/// Extension trait for registering a service implementation with a Router.
///
/// This trait is automatically implemented for all types that implement the service trait.
/// Prefer [`Router::add_service`](::connectrpc::Router::add_service) for
/// top-down registration; `register` remains available for compatibility
/// and cases where the service-first call shape is more convenient.
///
/// # Example
///
/// ```rust,ignore
/// use std::sync::Arc;
///
/// let service = Arc::new(MyServiceImpl);
/// let router = service.register(Router::new());
/// ```
pub trait GuestServiceExt: GuestService {
    /// Register this service implementation with a Router.
    ///
    /// Takes ownership of the `Arc<Self>` and returns a new Router with
    /// this service's methods registered.
    fn register(
        self: ::std::sync::Arc<Self>,
        router: ::connectrpc::Router,
    ) -> ::connectrpc::Router;
}
impl<S: GuestService> GuestServiceExt for S {
    fn register(
        self: ::std::sync::Arc<Self>,
        router: ::connectrpc::Router,
    ) -> ::connectrpc::Router {
        router
            .route_view_bidi_stream::<
                _,
                _,
                crate::proto::bruh::sandbox::v1::ExecResponse,
            >(
                GUEST_SERVICE_SERVICE_NAME,
                "Exec",
                ::connectrpc::view_bidi_streaming_handler_fn({
                    let svc = ::std::sync::Arc::clone(&self);
                    move |ctx, req| {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let req = ::connectrpc::dispatcher::codegen::into_stream_messages::<
                                crate::proto::bruh::sandbox::v1::ExecRequest,
                            >(req);
                            svc.exec(ctx, req).await
                        }
                    }
                }),
            )
            .with_spec(GUEST_SERVICE_EXEC_SPEC)
            .route_view_server_stream::<
                _,
                _,
                crate::proto::bruh::sandbox::v1::RunResponse,
            >(
                GUEST_SERVICE_SERVICE_NAME,
                "Run",
                ::connectrpc::view_streaming_handler_fn({
                    let svc = ::std::sync::Arc::clone(&self);
                    move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::RunRequestView<
                                'static,
                            >,
                        >|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::RunRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.run(ctx, sreq).await
                        }
                    }
                }),
            )
            .with_spec(GUEST_SERVICE_RUN_SPEC)
            .route_view_server_stream::<
                _,
                _,
                crate::proto::bruh::sandbox::v1::ReadFileResponse,
            >(
                GUEST_SERVICE_SERVICE_NAME,
                "ReadFile",
                ::connectrpc::view_streaming_handler_fn({
                    let svc = ::std::sync::Arc::clone(&self);
                    move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileRequestView<
                                'static,
                            >,
                        >|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::ReadFileRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.read_file(ctx, sreq).await
                        }
                    }
                }),
            )
            .with_spec(GUEST_SERVICE_READ_FILE_SPEC)
            .route_view_client_stream(
                GUEST_SERVICE_SERVICE_NAME,
                "WriteFile",
                ::connectrpc::view_client_streaming_handler_fn({
                    let svc = ::std::sync::Arc::clone(&self);
                    move |ctx, req, format| {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let req = ::connectrpc::dispatcher::codegen::into_stream_messages::<
                                crate::proto::bruh::sandbox::v1::WriteFileRequest,
                            >(req);
                            svc.write_file(ctx, req)
                                .await?
                                .encode::<
                                    crate::proto::bruh::sandbox::v1::WriteFileResponse,
                                >(format)
                        }
                    }
                }),
            )
            .with_spec(GUEST_SERVICE_WRITE_FILE_SPEC)
            .route_view(
                GUEST_SERVICE_SERVICE_NAME,
                "MakeDirectory",
                {
                    let svc = ::std::sync::Arc::clone(&self);
                    ::connectrpc::view_handler_fn(move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryRequestView<
                                'static,
                            >,
                        >,
                        format|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.make_directory(ctx, sreq)
                                .await?
                                .encode::<
                                    crate::proto::bruh::sandbox::v1::MakeDirectoryResponse,
                                >(format)
                        }
                    })
                },
            )
            .with_spec(GUEST_SERVICE_MAKE_DIRECTORY_SPEC)
            .route_view_bidi_stream::<
                _,
                _,
                crate::proto::bruh::sandbox::v1::ConnectResponse,
            >(
                GUEST_SERVICE_SERVICE_NAME,
                "Connect",
                ::connectrpc::view_bidi_streaming_handler_fn({
                    let svc = ::std::sync::Arc::clone(&self);
                    move |ctx, req| {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let req = ::connectrpc::dispatcher::codegen::into_stream_messages::<
                                crate::proto::bruh::sandbox::v1::ConnectRequest,
                            >(req);
                            svc.connect(ctx, req).await
                        }
                    }
                }),
            )
            .with_spec(GUEST_SERVICE_CONNECT_SPEC)
            .route_view(
                GUEST_SERVICE_SERVICE_NAME,
                "GetGuest",
                {
                    let svc = ::std::sync::Arc::clone(&self);
                    ::connectrpc::view_handler_fn(move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestRequestView<
                                'static,
                            >,
                        >,
                        format|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::GetGuestRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.get_guest(ctx, sreq)
                                .await?
                                .encode::<
                                    crate::proto::bruh::sandbox::v1::GetGuestResponse,
                                >(format)
                        }
                    })
                },
            )
            .with_spec(GUEST_SERVICE_GET_GUEST_SPEC)
            .route_view(
                GUEST_SERVICE_SERVICE_NAME,
                "Hold",
                {
                    let svc = ::std::sync::Arc::clone(&self);
                    ::connectrpc::view_handler_fn(move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::HoldRequestView<
                                'static,
                            >,
                        >,
                        format|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::HoldRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.hold(ctx, sreq)
                                .await?
                                .encode::<
                                    crate::proto::bruh::sandbox::v1::HoldResponse,
                                >(format)
                        }
                    })
                },
            )
            .with_spec(GUEST_SERVICE_HOLD_SPEC)
            .route_view(
                GUEST_SERVICE_SERVICE_NAME,
                "Release",
                {
                    let svc = ::std::sync::Arc::clone(&self);
                    ::connectrpc::view_handler_fn(move |
                        ctx,
                        req: ::buffa::view::OwnedView<
                            crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseRequestView<
                                'static,
                            >,
                        >,
                        format|
                    {
                        let svc = ::std::sync::Arc::clone(&svc);
                        async move {
                            let sreq = ::connectrpc::ServiceRequest::<
                                crate::proto::bruh::sandbox::v1::ReleaseRequest,
                            >::from_parts(req.reborrow(), req.bytes());
                            svc.release(ctx, sreq)
                                .await?
                                .encode::<
                                    crate::proto::bruh::sandbox::v1::ReleaseResponse,
                                >(format)
                        }
                    })
                },
            )
            .with_spec(GUEST_SERVICE_RELEASE_SPEC)
    }
}
/// Type-inference marker used by [`Router::add_service`](::connectrpc::Router::add_service).
#[doc(hidden)]
pub struct GuestServiceRegisterMarker;
impl<S: GuestService> ::connectrpc::ServiceRegister<GuestServiceRegisterMarker>
for ::std::sync::Arc<S> {
    fn register_service(self, router: ::connectrpc::Router) -> ::connectrpc::Router {
        <S as GuestServiceExt>::register(self, router)
    }
}
/// Monomorphic dispatcher for `GuestService`.
///
/// Unlike `.register(Router)` which type-erases each method into an `Arc<dyn ErasedHandler>` stored in a `HashMap`, this struct dispatches via a compile-time `match` on method name: no vtable, no hash lookup.
///
/// # Example
///
/// ```rust,ignore
/// use connectrpc::ConnectRpcService;
///
/// let server = GuestServiceServer::new(MyImpl);
/// let service = ConnectRpcService::new(server);
/// // hand `service` to axum/hyper as a fallback_service
/// ```
pub struct GuestServiceServer<T> {
    inner: ::std::sync::Arc<T>,
}
impl<T: GuestService> GuestServiceServer<T> {
    /// Wrap a service implementation in a monomorphic dispatcher.
    pub fn new(service: T) -> Self {
        Self {
            inner: ::std::sync::Arc::new(service),
        }
    }
    /// Wrap an already-`Arc`'d service implementation.
    pub fn from_arc(inner: ::std::sync::Arc<T>) -> Self {
        Self { inner }
    }
}
impl<T> Clone for GuestServiceServer<T> {
    fn clone(&self) -> Self {
        Self {
            inner: ::std::sync::Arc::clone(&self.inner),
        }
    }
}
impl<T: GuestService> ::connectrpc::Dispatcher for GuestServiceServer<T> {
    #[inline]
    fn lookup(
        &self,
        path: &str,
    ) -> Option<::connectrpc::dispatcher::codegen::MethodDescriptor> {
        let method = path.strip_prefix("bruh.sandbox.v1.GuestService/")?;
        match method {
            "Exec" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::bidi_streaming()
                        .with_spec(GUEST_SERVICE_EXEC_SPEC),
                )
            }
            "Run" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::server_streaming()
                        .with_spec(GUEST_SERVICE_RUN_SPEC),
                )
            }
            "ReadFile" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::server_streaming()
                        .with_spec(GUEST_SERVICE_READ_FILE_SPEC),
                )
            }
            "WriteFile" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::client_streaming()
                        .with_spec(GUEST_SERVICE_WRITE_FILE_SPEC),
                )
            }
            "MakeDirectory" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::unary(false)
                        .with_spec(GUEST_SERVICE_MAKE_DIRECTORY_SPEC),
                )
            }
            "Connect" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::bidi_streaming()
                        .with_spec(GUEST_SERVICE_CONNECT_SPEC),
                )
            }
            "GetGuest" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::unary(false)
                        .with_spec(GUEST_SERVICE_GET_GUEST_SPEC),
                )
            }
            "Hold" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::unary(false)
                        .with_spec(GUEST_SERVICE_HOLD_SPEC),
                )
            }
            "Release" => {
                Some(
                    ::connectrpc::dispatcher::codegen::MethodDescriptor::unary(false)
                        .with_spec(GUEST_SERVICE_RELEASE_SPEC),
                )
            }
            _ => None,
        }
    }
    fn call_unary(
        &self,
        path: &str,
        ctx: ::connectrpc::RequestContext,
        request: ::connectrpc::Payload,
        format: ::connectrpc::CodecFormat,
    ) -> ::connectrpc::dispatcher::codegen::UnaryResult {
        let Some(method) = path.strip_prefix("bruh.sandbox.v1.GuestService/") else {
            return ::connectrpc::dispatcher::codegen::unimplemented_unary(path);
        };
        let _ = (&ctx, &request, &format);
        match method {
            "MakeDirectory" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
                    >(request.encoded()?, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
                    >::from_parts(&req, &body);
                    svc.make_directory(ctx, req)
                        .await?
                        .encode::<
                            crate::proto::bruh::sandbox::v1::MakeDirectoryResponse,
                        >(format)
                })
            }
            "GetGuest" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::GetGuestRequest,
                    >(request.encoded()?, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::GetGuestRequest,
                    >::from_parts(&req, &body);
                    svc.get_guest(ctx, req)
                        .await?
                        .encode::<
                            crate::proto::bruh::sandbox::v1::GetGuestResponse,
                        >(format)
                })
            }
            "Hold" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::HoldRequest,
                    >(request.encoded()?, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::HoldRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::HoldRequest,
                    >::from_parts(&req, &body);
                    svc.hold(ctx, req)
                        .await?
                        .encode::<crate::proto::bruh::sandbox::v1::HoldResponse>(format)
                })
            }
            "Release" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::ReleaseRequest,
                    >(request.encoded()?, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::ReleaseRequest,
                    >::from_parts(&req, &body);
                    svc.release(ctx, req)
                        .await?
                        .encode::<
                            crate::proto::bruh::sandbox::v1::ReleaseResponse,
                        >(format)
                })
            }
            _ => ::connectrpc::dispatcher::codegen::unimplemented_unary(path),
        }
    }
    fn call_server_streaming(
        &self,
        path: &str,
        ctx: ::connectrpc::RequestContext,
        request: ::buffa::bytes::Bytes,
        format: ::connectrpc::CodecFormat,
    ) -> ::connectrpc::dispatcher::codegen::StreamingResult {
        let Some(method) = path.strip_prefix("bruh.sandbox.v1.GuestService/") else {
            return ::connectrpc::dispatcher::codegen::unimplemented_streaming(path);
        };
        let _ = (&ctx, &request, &format);
        match method {
            "Run" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::RunRequest,
                    >(request, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::RunRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::RunRequest,
                    >::from_parts(&req, &body);
                    let resp = svc.run(ctx, req).await?;
                    Ok(
                        resp
                            .map_body(|s| ::connectrpc::dispatcher::codegen::encode_response_stream::<
                                crate::proto::bruh::sandbox::v1::RunResponse,
                                _,
                                _,
                            >(s, format)),
                    )
                })
            }
            "ReadFile" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let body = ::connectrpc::dispatcher::codegen::request_proto_bytes::<
                        crate::proto::bruh::sandbox::v1::ReadFileRequest,
                    >(request, format)?;
                    let req: crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileRequestView<
                        '_,
                    > = ::connectrpc::dispatcher::codegen::decode_borrowed_request_view(
                        &body,
                        ctx.decode_options(),
                    )?;
                    let req = ::connectrpc::ServiceRequest::<
                        crate::proto::bruh::sandbox::v1::ReadFileRequest,
                    >::from_parts(&req, &body);
                    let resp = svc.read_file(ctx, req).await?;
                    Ok(
                        resp
                            .map_body(|s| ::connectrpc::dispatcher::codegen::encode_response_stream::<
                                crate::proto::bruh::sandbox::v1::ReadFileResponse,
                                _,
                                _,
                            >(s, format)),
                    )
                })
            }
            _ => ::connectrpc::dispatcher::codegen::unimplemented_streaming(path),
        }
    }
    fn call_client_streaming(
        &self,
        path: &str,
        ctx: ::connectrpc::RequestContext,
        requests: ::connectrpc::dispatcher::codegen::RequestStream,
        format: ::connectrpc::CodecFormat,
    ) -> ::connectrpc::dispatcher::codegen::UnaryResult {
        let Some(method) = path.strip_prefix("bruh.sandbox.v1.GuestService/") else {
            return ::connectrpc::dispatcher::codegen::unimplemented_unary(path);
        };
        let _ = (&ctx, &requests, &format);
        match method {
            "WriteFile" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let req_stream = ::connectrpc::dispatcher::codegen::decode_message_request_stream::<
                        crate::proto::bruh::sandbox::v1::WriteFileRequest,
                    >(requests, format, ctx.decode_options().clone());
                    svc.write_file(ctx, req_stream)
                        .await?
                        .encode::<
                            crate::proto::bruh::sandbox::v1::WriteFileResponse,
                        >(format)
                })
            }
            _ => ::connectrpc::dispatcher::codegen::unimplemented_unary(path),
        }
    }
    fn call_bidi_streaming(
        &self,
        path: &str,
        ctx: ::connectrpc::RequestContext,
        requests: ::connectrpc::dispatcher::codegen::RequestStream,
        format: ::connectrpc::CodecFormat,
    ) -> ::connectrpc::dispatcher::codegen::StreamingResult {
        let Some(method) = path.strip_prefix("bruh.sandbox.v1.GuestService/") else {
            return ::connectrpc::dispatcher::codegen::unimplemented_streaming(path);
        };
        let _ = (&ctx, &requests, &format);
        match method {
            "Exec" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let req_stream = ::connectrpc::dispatcher::codegen::decode_message_request_stream::<
                        crate::proto::bruh::sandbox::v1::ExecRequest,
                    >(requests, format, ctx.decode_options().clone());
                    let resp = svc.exec(ctx, req_stream).await?;
                    Ok(
                        resp
                            .map_body(|s| ::connectrpc::dispatcher::codegen::encode_response_stream::<
                                crate::proto::bruh::sandbox::v1::ExecResponse,
                                _,
                                _,
                            >(s, format)),
                    )
                })
            }
            "Connect" => {
                let svc = ::std::sync::Arc::clone(&self.inner);
                Box::pin(async move {
                    let req_stream = ::connectrpc::dispatcher::codegen::decode_message_request_stream::<
                        crate::proto::bruh::sandbox::v1::ConnectRequest,
                    >(requests, format, ctx.decode_options().clone());
                    let resp = svc.connect(ctx, req_stream).await?;
                    Ok(
                        resp
                            .map_body(|s| ::connectrpc::dispatcher::codegen::encode_response_stream::<
                                crate::proto::bruh::sandbox::v1::ConnectResponse,
                                _,
                                _,
                            >(s, format)),
                    )
                })
            }
            _ => ::connectrpc::dispatcher::codegen::unimplemented_streaming(path),
        }
    }
}
/// Client for this service.
///
/// Generic over `T: ClientTransport`. For **gRPC** (HTTP/2), use
/// `Http2Connection` — it has honest `poll_ready` and composes with
/// `tower::balance` for multi-connection load balancing. For **Connect
/// over HTTP/1.1** (or unknown protocol), use `HttpClient`.
///
/// # Example (gRPC / HTTP/2)
///
/// ```rust,ignore
/// use connectrpc::client::{Http2Connection, ClientConfig};
/// use connectrpc::Protocol;
///
/// let uri: http::Uri = "http://localhost:8080".parse()?;
/// let conn = Http2Connection::connect_plaintext(uri.clone()).await?.shared(1024);
/// let config = ClientConfig::new(uri).with_protocol(Protocol::Grpc);
///
/// let client = GuestServiceClient::new(conn, config);
/// let response = client.exec(request).await?;
/// ```
///
/// # Example (Connect / HTTP/1.1 or ALPN)
///
/// ```rust,ignore
/// use connectrpc::client::{HttpClient, ClientConfig};
///
/// let http = HttpClient::plaintext();  // cleartext http:// only
/// let config = ClientConfig::new("http://localhost:8080".parse()?);
///
/// let client = GuestServiceClient::new(http, config);
/// let response = client.exec(request).await?;
/// ```
///
/// # Working with the response
///
/// Unary calls return [`UnaryResponse<OwnedView<FooView>>`](::connectrpc::client::UnaryResponse).
/// [`view()`](::connectrpc::client::UnaryResponse::view) borrows the response
/// message, so field access is zero-copy:
///
/// ```rust,ignore
/// let resp = client.exec(request).await?;
/// let name: &str = resp.view().name;  // borrow into the response buffer
/// ```
///
/// If you need the owned struct (e.g. to store or pass by value), use
/// [`into_owned()`](::connectrpc::client::UnaryResponse::into_owned):
///
/// ```rust,ignore
/// let owned = client.exec(request).await?.into_owned();
/// ```
///
/// [`into_view()`](::connectrpc::client::UnaryResponse::into_view) keeps the
/// zero-copy decoded body (an `OwnedView`) without copying; field access on it
/// goes through `.reborrow()`. Streaming responses yield one
/// [`StreamMessage`](::connectrpc::StreamMessage) per received message from
/// `.message().await` — read fields zero-copy through the generated accessor
/// methods (`msg.name()`) or `.view()`, or convert with `.to_owned_message()`.
#[derive(Clone)]
pub struct GuestServiceClient<T> {
    transport: T,
    config: ::connectrpc::client::ClientConfig,
}
impl<T> GuestServiceClient<T>
where
    T: ::connectrpc::client::ClientTransport,
    <T::ResponseBody as ::connectrpc::http_body::Body>::Error: ::std::fmt::Display,
{
    /// Create a new client with the given transport and configuration.
    pub fn new(transport: T, config: ::connectrpc::client::ClientConfig) -> Self {
        Self { transport, config }
    }
    /// Get the client configuration.
    pub fn config(&self) -> &::connectrpc::client::ClientConfig {
        &self.config
    }
    /// Get a mutable reference to the client configuration.
    pub fn config_mut(&mut self) -> &mut ::connectrpc::client::ClientConfig {
        &mut self.config
    }
    /// Call the Exec RPC. Sends a request to /bruh.sandbox.v1.GuestService/Exec.
    pub async fn exec(
        &self,
    ) -> Result<
        ::connectrpc::client::BidiStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::ExecRequest,
            crate::proto::bruh::sandbox::v1::__buffa::view::ExecResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        self.exec_with_options(::connectrpc::client::CallOptions::default()).await
    }
    /// Call the Exec RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn exec_with_options(
        &self,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::BidiStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::ExecRequest,
            crate::proto::bruh::sandbox::v1::__buffa::view::ExecResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_bidi_stream(
                &self.transport,
                &self.config,
                GUEST_SERVICE_EXEC_SPEC.with_origin(::connectrpc::SpecOrigin::Client),
                options,
            )
            .await
    }
    /// Call the Run RPC. Sends a request to /bruh.sandbox.v1.GuestService/Run.
    pub async fn run(
        &self,
        request: crate::proto::bruh::sandbox::v1::RunRequest,
    ) -> Result<
        ::connectrpc::client::ServerStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::__buffa::view::RunResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        self.run_with_options(request, ::connectrpc::client::CallOptions::default())
            .await
    }
    /// Call the Run RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn run_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::RunRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::ServerStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::__buffa::view::RunResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_server_stream(
                &self.transport,
                &self.config,
                GUEST_SERVICE_RUN_SPEC.with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
    /// Call the ReadFile RPC. Sends a request to /bruh.sandbox.v1.GuestService/ReadFile.
    pub async fn read_file(
        &self,
        request: crate::proto::bruh::sandbox::v1::ReadFileRequest,
    ) -> Result<
        ::connectrpc::client::ServerStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        self.read_file_with_options(
                request,
                ::connectrpc::client::CallOptions::default(),
            )
            .await
    }
    /// Call the ReadFile RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn read_file_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::ReadFileRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::ServerStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::__buffa::view::ReadFileResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_server_stream(
                &self.transport,
                &self.config,
                GUEST_SERVICE_READ_FILE_SPEC
                    .with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
    /// Call the WriteFile RPC. Sends a request to /bruh.sandbox.v1.GuestService/WriteFile.
    ///
    /// `requests` is any `Stream<Item = ...> + Send + 'static` of
    /// request messages (the `ClientRequestStream` bound); messages
    /// are sent as the stream yields them. It backs the request
    /// body, so yield owned messages or feed the call from a
    /// channel-backed stream. For a collection that is already in
    /// hand, wrap it with `::connectrpc::stream_iter(...)`.
    ///
    /// Dropping the returned future cancels the call: the request
    /// body is dropped along with it, so messages the stream had
    /// not yet yielded are never delivered. A caller that needs the
    /// request delivered must drive the call to completion rather
    /// than, say, wrapping it in a `timeout`.
    pub async fn write_file(
        &self,
        requests: impl ::connectrpc::client::ClientRequestStream<
            crate::proto::bruh::sandbox::v1::WriteFileRequest,
        >,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        self.write_file_with_options(
                requests,
                ::connectrpc::client::CallOptions::default(),
            )
            .await
    }
    /// Call the WriteFile RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    ///
    /// `requests` is any `Stream<Item = ...> + Send + 'static` of
    /// request messages (the `ClientRequestStream` bound); messages
    /// are sent as the stream yields them. It backs the request
    /// body, so yield owned messages or feed the call from a
    /// channel-backed stream. For a collection that is already in
    /// hand, wrap it with `::connectrpc::stream_iter(...)`.
    ///
    /// Dropping the returned future cancels the call: the request
    /// body is dropped along with it, so messages the stream had
    /// not yet yielded are never delivered. A caller that needs the
    /// request delivered must drive the call to completion rather
    /// than, say, wrapping it in a `timeout`.
    pub async fn write_file_with_options(
        &self,
        requests: impl ::connectrpc::client::ClientRequestStream<
            crate::proto::bruh::sandbox::v1::WriteFileRequest,
        >,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::WriteFileResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_client_stream(
                &self.transport,
                &self.config,
                GUEST_SERVICE_WRITE_FILE_SPEC
                    .with_origin(::connectrpc::SpecOrigin::Client),
                requests,
                options,
            )
            .await
    }
    /// Call the MakeDirectory RPC. Sends a request to /bruh.sandbox.v1.GuestService/MakeDirectory.
    pub async fn make_directory(
        &self,
        request: crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        self.make_directory_with_options(
                request,
                ::connectrpc::client::CallOptions::default(),
            )
            .await
    }
    /// Call the MakeDirectory RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn make_directory_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::MakeDirectoryRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::MakeDirectoryResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_unary(
                &self.transport,
                &self.config,
                GUEST_SERVICE_MAKE_DIRECTORY_SPEC
                    .with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
    /// Call the Connect RPC. Sends a request to /bruh.sandbox.v1.GuestService/Connect.
    pub async fn connect(
        &self,
    ) -> Result<
        ::connectrpc::client::BidiStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::ConnectRequest,
            crate::proto::bruh::sandbox::v1::__buffa::view::ConnectResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        self.connect_with_options(::connectrpc::client::CallOptions::default()).await
    }
    /// Call the Connect RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn connect_with_options(
        &self,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::BidiStream<
            T::ResponseBody,
            crate::proto::bruh::sandbox::v1::ConnectRequest,
            crate::proto::bruh::sandbox::v1::__buffa::view::ConnectResponseView<'static>,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_bidi_stream(
                &self.transport,
                &self.config,
                GUEST_SERVICE_CONNECT_SPEC.with_origin(::connectrpc::SpecOrigin::Client),
                options,
            )
            .await
    }
    /// Call the GetGuest RPC. Sends a request to /bruh.sandbox.v1.GuestService/GetGuest.
    pub async fn get_guest(
        &self,
        request: crate::proto::bruh::sandbox::v1::GetGuestRequest,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        self.get_guest_with_options(
                request,
                ::connectrpc::client::CallOptions::default(),
            )
            .await
    }
    /// Call the GetGuest RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn get_guest_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::GetGuestRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::GetGuestResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_unary(
                &self.transport,
                &self.config,
                GUEST_SERVICE_GET_GUEST_SPEC
                    .with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
    /// Call the Hold RPC. Sends a request to /bruh.sandbox.v1.GuestService/Hold.
    pub async fn hold(
        &self,
        request: crate::proto::bruh::sandbox::v1::HoldRequest,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::HoldResponseView<'static>,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        self.hold_with_options(request, ::connectrpc::client::CallOptions::default())
            .await
    }
    /// Call the Hold RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn hold_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::HoldRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::HoldResponseView<'static>,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_unary(
                &self.transport,
                &self.config,
                GUEST_SERVICE_HOLD_SPEC.with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
    /// Call the Release RPC. Sends a request to /bruh.sandbox.v1.GuestService/Release.
    pub async fn release(
        &self,
        request: crate::proto::bruh::sandbox::v1::ReleaseRequest,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        self.release_with_options(request, ::connectrpc::client::CallOptions::default())
            .await
    }
    /// Call the Release RPC with explicit per-call options. Options override [`ClientConfig`](::connectrpc::client::ClientConfig) defaults.
    pub async fn release_with_options(
        &self,
        request: crate::proto::bruh::sandbox::v1::ReleaseRequest,
        options: ::connectrpc::client::CallOptions,
    ) -> Result<
        ::connectrpc::client::UnaryResponse<
            ::buffa::view::OwnedView<
                crate::proto::bruh::sandbox::v1::__buffa::view::ReleaseResponseView<
                    'static,
                >,
            >,
        >,
        ::connectrpc::ConnectError,
    > {
        ::connectrpc::client::call_unary(
                &self.transport,
                &self.config,
                GUEST_SERVICE_RELEASE_SPEC.with_origin(::connectrpc::SpecOrigin::Client),
                request,
                options,
            )
            .await
    }
}
