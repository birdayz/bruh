use super::*;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};

fn denied() -> ConnectError {
    ConnectError::permission_denied("this endpoint only accepts authorized session messaging")
}

fn failed(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::failed_precondition(format!("{error:#}"))
}

pub(super) fn identity_to_proto(identity: &Identity) -> pb::SessionMessageIdentity {
    pb::SessionMessageIdentity {
        owner: identity.owner.clone(),
        generation: identity.generation,
        session_path: identity
            .session
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        ..Default::default()
    }
}

pub(super) fn identity_from_proto(identity: &pb::SessionMessageIdentity) -> Identity {
    Identity {
        owner: identity.owner.clone(),
        generation: identity.generation,
        session: identity.session_path.as_ref().map(PathBuf::from),
    }
}

fn source_to_proto(source: &Source) -> pb::SessionMessageSource {
    pb::SessionMessageSource {
        identity: identity_to_proto(&source.identity).into(),
        agent: source.agent.clone(),
        ..Default::default()
    }
}

pub(super) fn source_from_proto(source: &pb::SessionMessageSource) -> Result<Source> {
    Ok(Source {
        identity: identity_from_proto(
            source
                .identity
                .as_option()
                .context("missing source identity")?,
        ),
        agent: source.agent.clone(),
    })
}

pub(super) fn kind_to_proto(kind: Kind) -> pb::SessionMessageKind {
    match kind {
        Kind::Note => pb::SessionMessageKind::SESSION_MESSAGE_KIND_NOTE,
        Kind::Request => pb::SessionMessageKind::SESSION_MESSAGE_KIND_REQUEST,
    }
}

pub(super) fn kind_from_proto(kind: pb::SessionMessageKind) -> Result<Kind> {
    match kind {
        pb::SessionMessageKind::SESSION_MESSAGE_KIND_NOTE => Ok(Kind::Note),
        pb::SessionMessageKind::SESSION_MESSAGE_KIND_REQUEST => Ok(Kind::Request),
        _ => bail!("unknown message kind"),
    }
}

fn authorization_to_proto(authorization: &Authorization) -> pb::SessionMessageAuthorization {
    pb::SessionMessageAuthorization {
        request_id: authorization.envelope.request_id.clone(),
        source: source_to_proto(&authorization.envelope.source).into(),
        recipient: identity_to_proto(&authorization.recipient).into(),
        kind: kind_to_proto(authorization.envelope.kind).into(),
        message: authorization.envelope.message.clone(),
        ..Default::default()
    }
}

pub(super) fn authorization_from_proto(
    authorization: &pb::SessionMessageAuthorization,
) -> Result<Authorization> {
    Ok(Authorization {
        recipient: identity_from_proto(
            authorization
                .recipient
                .as_option()
                .context("source authorization has no recipient")?,
        ),
        envelope: Envelope {
            request_id: authorization.request_id.clone(),
            source: source_from_proto(
                authorization
                    .source
                    .as_option()
                    .context("source authorization has no source")?,
            )?,
            kind: kind_from_proto(
                authorization
                    .kind
                    .as_known()
                    .context("unknown message kind")?,
            )?,
            message: authorization.message.clone(),
        },
    })
}

fn receipt_to_proto(receipt: &Receipt) -> pb::SessionMessageReceipt {
    pb::SessionMessageReceipt {
        request_id: receipt.request_id.clone(),
        recipient: identity_to_proto(&receipt.recipient).into(),
        kind: kind_to_proto(receipt.kind).into(),
        ..Default::default()
    }
}

pub(super) fn receipt_from_proto(receipt: &pb::SessionMessageReceipt) -> Result<Receipt> {
    Ok(Receipt {
        request_id: receipt.request_id.clone(),
        recipient: identity_from_proto(
            receipt
                .recipient
                .as_option()
                .context("missing recipient identity")?,
        ),
        kind: kind_from_proto(receipt.kind.as_known().context("unknown message kind")?)?,
    })
}

fn outcome_to_proto(outcome: &Outcome) -> pb::SessionMessageOutcome {
    pb::SessionMessageOutcome {
        receipt: receipt_to_proto(&outcome.receipt).into(),
        status: match outcome.status {
            OutcomeStatus::Completed => {
                pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_COMPLETED
            }
            OutcomeStatus::Stopped => {
                pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_STOPPED
            }
            OutcomeStatus::Failed => {
                pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_FAILED
            }
            OutcomeStatus::Discarded => {
                pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_DISCARDED
            }
            OutcomeStatus::Interrupted => {
                pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_INTERRUPTED
            }
        }
        .into(),
        text: outcome.text.clone(),
        ..Default::default()
    }
}

pub(super) fn outcome_from_proto(outcome: &pb::SessionMessageOutcome) -> Result<Outcome> {
    Ok(Outcome {
        receipt: receipt_from_proto(outcome.receipt.as_option().context("missing receipt")?)?,
        status: match outcome.status.as_known() {
            Some(pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_COMPLETED) => {
                OutcomeStatus::Completed
            }
            Some(pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_STOPPED) => {
                OutcomeStatus::Stopped
            }
            Some(pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_FAILED) => {
                OutcomeStatus::Failed
            }
            Some(pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_DISCARDED) => {
                OutcomeStatus::Discarded
            }
            Some(pb::SessionMessageOutcomeStatus::SESSION_MESSAGE_OUTCOME_STATUS_INTERRUPTED) => {
                OutcomeStatus::Interrupted
            }
            _ => bail!("unknown outcome status"),
        },
        text: outcome.text.clone(),
    })
}

macro_rules! unsupported {
    ($($method:ident($request:ident) -> $response:ident),* $(,)?) => {$(
        async fn $method(&self, _: RequestContext, _: ServiceRequest<'_, pb::$request>) -> ServiceResult<pb::$response> { Err(denied()) }
    )*};
}

#[allow(refining_impl_trait)]
impl crate::connect::bruh::web::v1::BruhService for Endpoint {
    async fn send_session_message(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SendSessionMessageRequest>,
    ) -> ServiceResult<pb::SendSessionMessageResponse> {
        let receipt = self
            .send_message(request.to_owned_message())
            .await
            .map_err(failed)?;
        Ok(Response::new(pb::SendSessionMessageResponse {
            receipt: receipt_to_proto(&receipt).into(),
            ..Default::default()
        }))
    }

    async fn wait_session_message(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::WaitSessionMessageRequest>,
    ) -> ServiceResult<pb::WaitSessionMessageResponse> {
        let outcome = self
            .wait_message(request.to_owned_message())
            .await
            .map_err(failed)?;
        Ok(Response::new(pb::WaitSessionMessageResponse {
            outcome: outcome_to_proto(&outcome).into(),
            ..Default::default()
        }))
    }

    async fn dictate(
        &self,
        _: RequestContext,
        _: connectrpc::InboundStream<pb::DictateRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::DictateResponse>> {
        Err(ConnectError::unimplemented("not a dictation endpoint"))
    }

    async fn authorize_session_message(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::AuthorizeSessionMessageRequest>,
    ) -> ServiceResult<pb::AuthorizeSessionMessageResponse> {
        #[cfg(test)]
        pause_at(&self.authorization_gate).await;
        let authorization = self
            .authorize_message(request.to_owned_message())
            .map_err(failed)?;
        #[cfg(test)]
        let authorization = self
            .authorization_response
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(authorization);
        Ok(Response::new(pb::AuthorizeSessionMessageResponse {
            authorization: authorization_to_proto(&authorization).into(),
            ..Default::default()
        }))
    }

    async fn validate_session_message_source(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ValidateSessionMessageSourceRequest>,
    ) -> ServiceResult<pb::ValidateSessionMessageSourceResponse> {
        if self.closed.is_cancelled() {
            return Err(denied());
        }
        let source = self
            .grants
            .lock()
            .unwrap()
            .get(request.grant)
            .ok_or_else(denied)?
            .source()
            .map_err(failed)?;
        Ok(Response::new(pb::ValidateSessionMessageSourceResponse {
            source: source_to_proto(&source).into(),
            ..Default::default()
        }))
    }

    async fn watch(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::WatchResponse>> {
        Err(denied())
    }

    async fn watch_conversations(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchConversationsRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::WatchConversationsResponse>> {
        Err(denied())
    }

    async fn prepare_provider_setup(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::PrepareProviderSetupRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::PrepareProviderSetupResponse>> {
        Err(denied())
    }

    async fn start_provider_login(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::StartProviderLoginRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::StartProviderLoginResponse>> {
        Err(denied())
    }

    async fn watch_host(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchHostRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::WatchHostResponse>> {
        Err(denied())
    }

    async fn watch_task_output(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchTaskOutputRequest>,
    ) -> ServiceResult<connectrpc::ServiceStream<pb::WatchTaskOutputResponse>> {
        Err(denied())
    }

    unsupported! {
        get_account(GetAccountRequest) -> GetAccountResponse,
        list_providers(ListProvidersRequest) -> ListProvidersResponse,
        submit_provider_login(SubmitProviderLoginRequest) -> SubmitProviderLoginResponse,
        get_provider_setup(GetProviderSetupRequest) -> GetProviderSetupResponse,
        save_provider_setup(SaveProviderSetupRequest) -> SaveProviderSetupResponse,
        get_model_info(GetModelInfoRequest) -> GetModelInfoResponse,
        get_provider_quota(GetProviderQuotaRequest) -> GetProviderQuotaResponse,
        list_conversations(ListConversationsRequest) -> ListConversationsResponse,
        create_conversation(CreateConversationRequest) -> CreateConversationResponse,
        fork_conversation(ForkConversationRequest) -> ForkConversationResponse,
        rename_conversation(RenameConversationRequest) -> RenameConversationResponse,
        get_transcript(GetTranscriptRequest) -> GetTranscriptResponse,
        send(SendRequest) -> SendResponse,
        stop(StopRequest) -> StopResponse,
        configure(ConfigureRequest) -> ConfigureResponse,
        compact(CompactRequest) -> CompactResponse,
        run_action(RunActionRequest) -> RunActionResponse,
        delete_agent(DeleteAgentRequest) -> DeleteAgentResponse,
        report_panel_view(ReportPanelViewRequest) -> ReportPanelViewResponse,
        list_execution_calls(ListExecutionCallsRequest) -> ListExecutionCallsResponse,
        force_switch(ForceSwitchRequest) -> ForceSwitchResponse,
        switch_session(SwitchSessionRequest) -> SwitchSessionResponse,
        list_browser_profiles(ListBrowserProfilesRequest) -> ListBrowserProfilesResponse,
        set_browser_profile(SetBrowserProfileRequest) -> SetBrowserProfileResponse,
        open_browser(OpenBrowserRequest) -> OpenBrowserResponse,
        start_browser_stream(StartBrowserStreamRequest) -> StartBrowserStreamResponse,
        answer_browser_stream(AnswerBrowserStreamRequest) -> AnswerBrowserStreamResponse,
        switch_browser_stream(SwitchBrowserStreamRequest) -> SwitchBrowserStreamResponse,
        stop_browser_stream(StopBrowserStreamRequest) -> StopBrowserStreamResponse,
        control_browser(ControlBrowserRequest) -> ControlBrowserResponse,
        browser_input(BrowserInputRequest) -> BrowserInputResponse,
        get_browser_frame(GetBrowserFrameRequest) -> GetBrowserFrameResponse,
        resolve_secret_request(ResolveSecretRequestRequest) -> ResolveSecretRequestResponse,
        unlock_vault(UnlockVaultRequest) -> UnlockVaultResponse,
        lock_vault(LockVaultRequest) -> LockVaultResponse,
        sync_vault(SyncVaultRequest) -> SyncVaultResponse,
        revoke_secret_lease(RevokeSecretLeaseRequest) -> RevokeSecretLeaseResponse,
        run_mcp_action(RunMcpActionRequest) -> RunMcpActionResponse,
        save_mcp_server(SaveMcpServerRequest) -> SaveMcpServerResponse,
        remove_mcp_server(RemoveMcpServerRequest) -> RemoveMcpServerResponse,
        save_mcp_settings(SaveMcpSettingsRequest) -> SaveMcpSettingsResponse,
    }
}
