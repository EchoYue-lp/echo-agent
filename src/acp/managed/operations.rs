use super::super::session::validate_session_paths;
use super::*;
use v::{AgentResponse as Out, ClientRequest as In};

impl AcpManagedHost {
    pub(super) async fn dispatch(
        &self,
        request: In,
        initial: wire::Initial,
        services: &AcpConnectionServices,
        peer: &ConnectionTo<Client>,
    ) -> v::Result<Out> {
        let sessions = services.sessions();
        sessions
            .capabilities()
            .await
            .map_err(|_| Error::invalid_request())?;
        if let In::AuthenticateRequest(r) = &request {
            let Some(method) = &self.inner.auth_method else {
                return Err(Error::method_not_found());
            };
            if method.id != r.method_id {
                return Err(bad("unknown authentication method"));
            }
            self.inner
                .factory
                .authenticate()
                .await
                .map_err(|_| Error::auth_required())?;
            self.inner.authorized.store(true, Ordering::Release);
            peer.send_notification(self.auth_update())?;
            return Ok(Out::AuthenticateResponse(v::AuthenticateResponse::new()));
        }
        self.ensure_access()?;
        match request {
            In::LogoutRequest(_) => {
                if self.inner.auth_method.is_none() {
                    return Err(Error::method_not_found());
                }
                self.inner.authorized.store(false, Ordering::Release);
                sessions.close_active().await.map_err(internal)?;
                self.inner.factory.logout().await.map_err(internal)?;
                peer.send_notification(self.auth_update())?;
                Ok(Out::LogoutResponse(v::LogoutResponse::new()))
            }
            In::ListSessionsRequest(r) => Ok(Out::ListSessionsResponse(self.list(r).await?)),
            In::CloseSessionRequest(r) => {
                sessions
                    .close_session(&r.session_id)
                    .await
                    .map_err(internal)?;
                Ok(Out::CloseSessionResponse(v::CloseSessionResponse::new()))
            }
            In::DeleteSessionRequest(r) => {
                if sessions.get(&r.session_id).await.is_some() {
                    return Err(bad("close session before deleting"));
                }
                self.delete(&r.session_id)?;
                Ok(Out::DeleteSessionResponse(v::DeleteSessionResponse::new()))
            }
            In::LoadSessionRequest(r) => {
                let settings = self
                    .restore(
                        services,
                        peer,
                        r.session_id,
                        v::NewSessionRequest::new(r.cwd)
                            .additional_directories(r.additional_directories)
                            .mcp_servers(r.mcp_servers)
                            .meta(r.meta),
                        initial,
                        true,
                    )
                    .await?;
                Ok(Out::LoadSessionResponse(
                    v::LoadSessionResponse::new()
                        .modes(settings.modes())
                        .config_options(self.options_for(&settings)),
                ))
            }
            In::ResumeSessionRequest(r) => {
                let settings = self
                    .restore(
                        services,
                        peer,
                        r.session_id,
                        v::NewSessionRequest::new(r.cwd)
                            .additional_directories(r.additional_directories)
                            .mcp_servers(r.mcp_servers)
                            .meta(r.meta),
                        initial,
                        false,
                    )
                    .await?;
                Ok(Out::ResumeSessionResponse(
                    v::ResumeSessionResponse::new()
                        .modes(settings.modes())
                        .config_options(self.options_for(&settings)),
                ))
            }
            In::SetSessionModeRequest(r) => {
                self.configure(services, peer, r.session_id, "mode", &r.mode_id.0)
                    .await?;
                Ok(Out::SetSessionModeResponse(v::SetSessionModeResponse::new()))
            }
            In::SetSessionConfigOptionRequest(r) => {
                let value = r
                    .value
                    .as_value_id()
                    .ok_or_else(|| bad("select value required"))?;
                let options = self
                    .configure(services, peer, r.session_id, &r.config_id.0, &value.0)
                    .await?;
                Ok(Out::SetSessionConfigOptionResponse(
                    v::SetSessionConfigOptionResponse::new(options),
                ))
            }
            _ => Err(Error::method_not_found()),
        }
    }

    async fn restore(
        &self,
        services: &AcpConnectionServices,
        peer: &ConnectionTo<Client>,
        id: v::SessionId,
        request: v::NewSessionRequest,
        initial: wire::Initial,
        replay: bool,
    ) -> v::Result<AcpSessionSettings> {
        validate_session_paths(&request).map_err(|_| bad("invalid session paths"))?;
        let sessions = services.sessions();
        if sessions.get(&id).await.is_some() {
            return Err(bad("session already active"));
        }
        if !self.exists(&id)? {
            return Err(Error::resource_not_found(None));
        }
        let context = AcpSessionContext {
            session_id: id.clone(),
            cwd: request.cwd,
            additional_directories: request.additional_directories,
            mcp_servers: request.mcp_servers,
            client_capabilities: sessions.capabilities().await.map_err(internal)?,
            meta: request.meta,
        };
        sessions
            .open_session(context, true, initial)
            .await
            .map_err(internal)?;
        let result = async {
            services.ensure_admission().map_err(internal)?;
            let session = sessions
                .get(&id)
                .await
                .ok_or_else(|| Error::resource_not_found(None))?;
            let live = session.managed.as_ref().ok_or_else(Error::internal_error)?;
            if replay {
                live.replay(peer).await?;
            }
            Ok(live.settings().await)
        }
        .await;
        if result.is_err() {
            sessions.close_session(&id).await.map_err(internal)?;
        }
        result
    }
    async fn configure(
        &self,
        services: &AcpConnectionServices,
        peer: &ConnectionTo<Client>,
        id: v::SessionId,
        key: &str,
        value: &str,
    ) -> v::Result<Vec<v::SessionConfigOption>> {
        let session = services
            .sessions()
            .get(&id)
            .await
            .ok_or_else(|| Error::resource_not_found(None))?;
        session
            .ensure_idle()
            .map_err(|_| bad("cannot configure a busy session"))?;
        let live = session.managed.as_ref().ok_or_else(Error::internal_error)?;
        let settings = live.change(key, value, &self.inner.options).await?;
        let options = self.options_for(&settings);
        if key == "mode" {
            peer.send_notification(v::SessionNotification::new(
                id.clone(),
                v::SessionUpdate::CurrentModeUpdate(v::CurrentModeUpdate::new(settings.mode)),
            ))?;
        }
        peer.send_notification(v::SessionNotification::new(
            id,
            v::SessionUpdate::ConfigOptionUpdate(v::ConfigOptionUpdate::new(options.clone())),
        ))?;
        Ok(options)
    }
}
