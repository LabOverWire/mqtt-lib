use crate::broker::auth::EnhancedAuthStatus;
use crate::error::{MqttError, Result};
use crate::packet::auth::AuthPacket;
use crate::packet::disconnect::DisconnectPacket;
use crate::packet::Packet;
use crate::protocol::v5::reason_codes::ReasonCode;
use crate::time::Duration;
use std::collections::HashSet;
use tokio::time::timeout;
use tracing::warn;

use super::{AuthState, ClientHandler};

const AUTH_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

impl ClientHandler {
    pub(super) async fn handle_auth(&mut self, auth: AuthPacket) -> Result<()> {
        let Some(client_id) = self.client_id.clone() else {
            return Err(MqttError::ProtocolError(
                "AUTH received before CONNECT".to_string(),
            ));
        };
        let Some(expected_method) = self.auth_method.clone() else {
            return self
                .refuse_auth(
                    ReasonCode::ProtocolError,
                    "AUTH on a connection that did not use enhanced authentication",
                )
                .await;
        };
        match auth.authentication_method() {
            None => {
                return self
                    .refuse_auth(
                        ReasonCode::ProtocolError,
                        "AUTH without an authentication method",
                    )
                    .await;
            }
            Some(method) if method != expected_method => {
                return self
                    .refuse_auth(
                        ReasonCode::BadAuthenticationMethod,
                        "AUTH with another authentication method",
                    )
                    .await;
            }
            Some(_) => {}
        }

        match auth.reason_code {
            ReasonCode::ContinueAuthentication if self.auth_state == AuthState::InProgress => {
                self.handle_continue_auth(&expected_method, &auth, &client_id)
                    .await
            }
            ReasonCode::ReAuthenticate
                if self.auth_state != AuthState::NotStarted && self.pending_connect.is_none() =>
            {
                self.handle_reauthenticate(&expected_method, &auth, &client_id)
                    .await
            }
            reason_code => {
                self.refuse_auth(
                    ReasonCode::ProtocolError,
                    &format!("Unexpected AUTH reason code: {reason_code:?}"),
                )
                .await
            }
        }
    }

    async fn refuse_auth(&mut self, reason_code: ReasonCode, message: &str) -> Result<()> {
        warn!(reason_code = ?reason_code, "{message}");
        if self.pending_connect.take().is_some() {
            let connack = self.new_connack(false, reason_code);
            self.write_to_client(Packet::ConnAck(connack)).await?;
        } else if self.protocol_version == 5 {
            let disconnect_reason = match reason_code {
                ReasonCode::BadAuthenticationMethod => ReasonCode::ProtocolError,
                other => other,
            };
            let disconnect = DisconnectPacket::new(disconnect_reason);
            self.write_to_client(Packet::Disconnect(disconnect)).await?;
        }
        Err(MqttError::ProtocolError(message.to_string()))
    }

    async fn adopt_reauthenticated_user(
        &mut self,
        user_id: Option<String>,
        roles: Option<HashSet<String>>,
    ) -> Result<()> {
        let Some(user_id) = user_id else {
            return Ok(());
        };
        let unchanged = self.user_id.as_deref() == Some(user_id.as_str());
        let owner = Some(user_id);
        self.user_id.clone_from(&owner);
        self.roles = roles.map(Vec::from_iter).unwrap_or_default();
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        let dropped = self.drop_unauthorized_subscriptions(&mut session).await;
        if unchanged && dropped.is_empty() {
            self.session = Some(session);
            return Ok(());
        }
        session.user_id.clone_from(&owner);
        let kept = session.subscriptions.clone();
        let slot = self.router.lock_session(&session.client_id).await;
        if !self
            .router
            .is_current_owner(&session.client_id, self.generation)
            .await
        {
            self.session = Some(session);
            return Ok(());
        }
        for filter in &dropped {
            self.router
                .unsubscribe_on_every_flow(Some(self.generation), &session.client_id, filter)
                .await;
        }
        self.session = Some(session);
        self.persist_or_restore_routes(&slot, move |session| {
            session.user_id = owner;
            session.subscriptions = kept;
        })
        .await
    }

    async fn handle_continue_auth(
        &mut self,
        auth_method: &str,
        auth: &AuthPacket,
        client_id: &str,
    ) -> Result<()> {
        let exchange = self.auth_provider.authenticate_enhanced_from(
            auth_method,
            auth.authentication_data(),
            client_id,
            self.client_addr,
        );
        let result = timeout(AUTH_EXCHANGE_TIMEOUT, exchange)
            .await
            .map_err(|_| MqttError::Timeout)??;

        match result.status {
            EnhancedAuthStatus::Success => {
                self.auth_state = AuthState::Completed;

                if let Some(pending) = self.pending_connect.take() {
                    self.user_id = result.user_id;
                    self.roles = result.roles.map(Vec::from_iter).unwrap_or_default();
                    self.connack_auth_data = result.auth_data;
                    self.authenticated_connect = Some(pending);
                } else {
                    self.adopt_reauthenticated_user(result.user_id, result.roles)
                        .await?;
                    let success_auth = Self::auth_success(result.auth_method, result.auth_data)?;
                    self.write_to_client(Packet::Auth(success_auth)).await?;
                }
            }
            EnhancedAuthStatus::Continue => {
                let continue_auth =
                    AuthPacket::continue_authentication(result.auth_method, result.auth_data)?;
                self.write_to_client(Packet::Auth(continue_auth)).await?;
            }
            EnhancedAuthStatus::Failed => {
                let reason_string = if self.request_problem_information {
                    result.reason_string
                } else {
                    None
                };
                if self.pending_connect.take().is_some() {
                    let mut connack = self.new_connack(false, result.reason_code);
                    if let Some(reason) = reason_string.filter(|_| self.protocol_version == 5) {
                        connack.properties.set_reason_string(reason);
                    }
                    self.write_to_client(Packet::ConnAck(connack)).await?;
                } else if self.protocol_version == 5 {
                    let mut disconnect = DisconnectPacket::new(result.reason_code);
                    if let Some(reason) = reason_string {
                        disconnect.properties.set_reason_string(reason);
                    }
                    self.write_to_client(Packet::Disconnect(disconnect)).await?;
                }
                return Err(MqttError::AuthenticationFailed);
            }
        }
        Ok(())
    }

    async fn handle_reauthenticate(
        &mut self,
        auth_method: &str,
        auth: &AuthPacket,
        client_id: &str,
    ) -> Result<()> {
        let exchange = self.auth_provider.reauthenticate_from(
            auth_method,
            auth.authentication_data(),
            client_id,
            self.user_id.as_deref(),
            self.client_addr,
        );
        let result = timeout(AUTH_EXCHANGE_TIMEOUT, exchange)
            .await
            .map_err(|_| MqttError::Timeout)??;

        match result.status {
            EnhancedAuthStatus::Success => {
                self.auth_state = AuthState::Completed;
                self.adopt_reauthenticated_user(result.user_id, result.roles)
                    .await?;
                let success_auth = Self::auth_success(result.auth_method, result.auth_data)?;
                self.write_to_client(Packet::Auth(success_auth)).await?;
            }
            EnhancedAuthStatus::Continue => {
                self.auth_state = AuthState::InProgress;
                let continue_auth =
                    AuthPacket::continue_authentication(result.auth_method, result.auth_data)?;
                self.write_to_client(Packet::Auth(continue_auth)).await?;
            }
            EnhancedAuthStatus::Failed => {
                if self.protocol_version == 5 {
                    let disconnect = DisconnectPacket::new(result.reason_code);
                    self.write_to_client(Packet::Disconnect(disconnect)).await?;
                }
                return Err(MqttError::AuthenticationFailed);
            }
        }
        Ok(())
    }

    fn auth_success(auth_method: String, auth_data: Option<Vec<u8>>) -> Result<AuthPacket> {
        let mut success = AuthPacket::success(auth_method)?;
        if let Some(data) = auth_data {
            success.properties.set_authentication_data(data.into());
        }
        Ok(success)
    }
}
