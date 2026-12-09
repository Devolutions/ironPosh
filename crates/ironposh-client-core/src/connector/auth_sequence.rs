use std::fmt::{Debug, Display};

use base64::Engine;
use sspi::{NegotiateConfig, ntlm::NtlmConfig};
use tracing::warn;

use crate::{
    PwshCoreError,
    connector::{
        authenticator::{
            SecContextMaybeInit, SecurityContextBuilder, SspiAuthenticator, SspiConfig,
            SspiContext, Token,
        },
        config::{AuthenticatorConfig, SspiAuthConfig},
        connection_pool::{ConnectionId, TrySend},
        encryption::EncryptionProvider,
        http::{HttpBody, HttpBuilder, HttpRequest, HttpResponse},
    },
};

#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SspiAuthContext {
    Ntlm(SspiContext<sspi::ntlm::Ntlm>),
    Kerberos(SspiContext<sspi::kerberos::Kerberos>),
    Negotiate(SspiContext<sspi::negotiate::Negotiate>),
}

pub struct SecurityContextBuilderHolder<'ctx> {
    ntlm: Option<SecurityContextBuilder<'ctx, sspi::ntlm::Ntlm>>,
    kerberos: Option<SecurityContextBuilder<'ctx, sspi::kerberos::Kerberos>>,
    negotiate: Option<SecurityContextBuilder<'ctx, sspi::negotiate::Negotiate>>,
}

impl<'ctx> SecurityContextBuilderHolder<'ctx> {
    pub(crate) fn new() -> Self {
        SecurityContextBuilderHolder {
            ntlm: None,
            kerberos: None,
            negotiate: None,
        }
    }

    pub fn as_mut_ntlm(&mut self) -> &mut Option<SecurityContextBuilder<'ctx, sspi::ntlm::Ntlm>> {
        &mut self.ntlm
    }

    pub fn as_mut_kerberos(
        &mut self,
    ) -> &mut Option<SecurityContextBuilder<'ctx, sspi::kerberos::Kerberos>> {
        &mut self.kerberos
    }

    pub fn as_mut_negotiate(
        &mut self,
    ) -> &mut Option<SecurityContextBuilder<'ctx, sspi::negotiate::Negotiate>> {
        &mut self.negotiate
    }

    pub fn clear(&mut self) {
        self.ntlm = None;
        self.kerberos = None;
        self.negotiate = None;
    }
}

impl SspiAuthContext {
    pub fn new(
        sspi_config: SspiAuthConfig,
        channel_binding: Option<Vec<u8>>,
    ) -> Result<Self, crate::PwshCoreError> {
        match sspi_config {
            SspiAuthConfig::NTLM {
                identity,
                target: target_name,
            } => SspiContext::new_ntlm(
                identity,
                SspiConfig::with_channel_binding(target_name, channel_binding),
            )
            .map(SspiAuthContext::Ntlm),

            SspiAuthConfig::Kerberos {
                identity,
                kerberos_config,
                target: target_name,
            } => SspiContext::new_kerberos(
                identity,
                kerberos_config.into(),
                SspiConfig::with_channel_binding(target_name, channel_binding),
            )
            .map(SspiAuthContext::Kerberos),

            SspiAuthConfig::Negotiate {
                identity,
                kerberos_config,
                target: target_name,
            } => {
                let sspi_config = SspiConfig::with_channel_binding(target_name, channel_binding);

                let client_computer_name = whoami::fallible::hostname().map_err(|e| {
                    crate::PwshCoreError::InternalError(format!(
                        "Failed to get local hostname: {e}"
                    ))
                })?;

                let config = if let Some(kerberos_config) = kerberos_config {
                    let kerberos_config: sspi::kerberos::config::KerberosConfig =
                        kerberos_config.into();

                    NegotiateConfig::from_protocol_config(
                        Box::new(kerberos_config),
                        client_computer_name,
                    )
                } else {
                    let ntlm_config = NtlmConfig::new(client_computer_name.clone());

                    NegotiateConfig::from_protocol_config(
                        Box::new(ntlm_config),
                        client_computer_name,
                    )
                };

                SspiContext::new_negotiate(identity, config, sspi_config)
                    .map(SspiAuthContext::Negotiate)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuthSequenceConfig {
    pub authenticator_config: AuthenticatorConfig,
    /// Whether SSPI message sealing is required (derived from TransportSecurity)
    pub require_sspi_sealing: bool,
}

impl AuthSequenceConfig {
    pub fn new(config: AuthenticatorConfig, require_sspi_sealing: bool) -> Self {
        Self {
            authenticator_config: config,
            require_sspi_sealing,
        }
    }
}

pub struct SspiAuthSequence {
    context: SspiAuthContext,
    http_builder: HttpBuilder,
    require_encryption: bool,
}

pub enum SecCtxInited {
    Continue(HttpRequest),
    Done(Option<Token>),
}

#[expect(clippy::missing_fields_in_debug)]
impl Debug for SspiAuthSequence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSequence")
            .field("context", &"AnyAuthContext { ... }")
            .field("http_builder", &self.http_builder)
            .finish()
    }
}

impl SspiAuthSequence {
    pub(crate) fn new(
        sspi_auth_config: SspiAuthConfig,
        require_encryption: bool,
        http_builder: HttpBuilder,
        channel_binding: Option<Vec<u8>>,
    ) -> Result<Self, crate::PwshCoreError> {
        let context = SspiAuthContext::new(sspi_auth_config, channel_binding)?;
        Ok(Self {
            context,
            http_builder,
            require_encryption,
        })
    }

    pub fn try_init_sec_context<'ctx, 'builder, 'generator>(
        &'ctx mut self,
        response: Option<&HttpResponse>,
        sec_ctx_holder: &'builder mut SecurityContextBuilderHolder<'ctx>,
    ) -> Result<SecContextMaybeInit<'generator>, PwshCoreError>
    where
        'ctx: 'builder,
        'builder: 'generator,
    {
        Ok(match &mut self.context {
            SspiAuthContext::Ntlm(auth_context) => SspiAuthenticator::try_init_sec_context(
                response,
                auth_context,
                sec_ctx_holder.as_mut_ntlm(),
                self.require_encryption,
            )?,
            SspiAuthContext::Kerberos(auth_context) => SspiAuthenticator::try_init_sec_context(
                response,
                auth_context,
                sec_ctx_holder.as_mut_kerberos(),
                self.require_encryption,
            )?,
            SspiAuthContext::Negotiate(auth_context) => SspiAuthenticator::try_init_sec_context(
                response,
                auth_context,
                sec_ctx_holder.as_mut_negotiate(),
                self.require_encryption,
            )?,
        })
    }

    /// A failed KDC request goes to SSPI as an error instead of ending the
    /// connection, so Negotiate can fall back to NTLM the way Windows does.
    pub fn resume(
        generator_holder: crate::connector::authenticator::GeneratorHolder<'_>,
        kdc_response: Result<Vec<u8>, impl Display>,
    ) -> Result<SecContextMaybeInit<'_>, PwshCoreError> {
        let kdc_response = kdc_response.map_err(|e| {
            let error = format!("{e:#}");
            warn!(%error, "KDC request failed, handing the error to SSPI");
            sspi::Error::new(
                sspi::ErrorKind::NoAuthenticatingAuthority,
                format!("KDC request failed: {error}"),
            )
        });
        SspiAuthenticator::resume(generator_holder, kdc_response)
    }

    /// Drive the next SSPI leg. `operation_body` is `Some` only when sealing is
    /// off (HTTPS): in that mode the auth token has no sealed body to ride in, and
    /// the server (HTTP.SYS) re-challenges a token-less operation request and
    /// closes the connection — so we attach the actual operation SOAP to each
    /// challenge leg (RFC 4559 / requests-kerberos `force_preemptive` style). The
    /// leg that finally authenticates therefore also carries (and the server
    /// processes) the operation, and its 200 is the operation response.
    pub(crate) fn process_initialized_sec_context(
        &mut self,
        sec_context: &crate::connector::authenticator::SecContextInit,
        operation_body: Option<&str>,
    ) -> Result<SecCtxInited, PwshCoreError> {
        let res = match &mut self.context {
            SspiAuthContext::Ntlm(auth_context) => {
                SspiAuthenticator::process_initialized_sec_context(auth_context, sec_context)
            }
            SspiAuthContext::Kerberos(auth_context) => {
                SspiAuthenticator::process_initialized_sec_context(auth_context, sec_context)
            }
            SspiAuthContext::Negotiate(auth_context) => {
                SspiAuthenticator::process_initialized_sec_context(auth_context, sec_context)
            }
        }?;

        match res {
            super::authenticator::ActionReqired::TryInitSecContextAgain { token } => {
                self.http_builder.with_auth_header(token.0);
                let body = operation_body
                    .map_or_else(HttpBody::empty, |xml| HttpBody::Xml(xml.to_owned()));
                Ok(SecCtxInited::Continue(self.http_builder.post(body)))
            }
            super::authenticator::ActionReqired::Done { token } => Ok(SecCtxInited::Done(token)),
        }
    }

    /// Whether SSPI message sealing is in effect (HTTP). When false (HTTPS),
    /// operation auth must ride the challenge legs instead of a sealed body.
    pub(crate) fn require_encryption(&self) -> bool {
        self.require_encryption
    }

    pub fn when_finish(self) -> Authenticated {
        let Self {
            context,
            http_builder,
            require_encryption,
        } = self;

        Authenticated {
            encryption_provider: EncryptionProvider::new(context, require_encryption),
            http_builder,
        }
    }

    /// Start SSPI authentication sequence
    pub(crate) fn start(self, xml: &str, conn_id: ConnectionId) -> TrySend {
        TrySend::AuthNeeded {
            auth_sequence: PostConAuthSequence {
                auth_sequence: self,
                queued_xml: xml.to_owned(),
                conn_id,
            },
        }
    }
}

pub struct Authenticated {
    pub(crate) encryption_provider: EncryptionProvider,
    pub(crate) http_builder: HttpBuilder,
}

// ============================================================================
// NEW ENUM-BASED AUTH SEQUENCE IMPLEMENTATION
// ============================================================================

/// The post-connection state machine used for SSPI rounds.
#[derive(Debug)]
pub struct PostConAuthSequence {
    pub auth_sequence: SspiAuthSequence,
    pub queued_xml: String,
    pub conn_id: ConnectionId,
}

/// Drives auth for a newly created connection.
#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum AuthSequence {
    Sspi(SspiAuthSequence),
    Basic(BasicAuthSequence),
}

/// Basic engine (new, zero-round)
#[derive(Debug)]
pub struct BasicAuthSequence {
    username: String,
    password: String,
    http_builder: HttpBuilder,
}

impl BasicAuthSequence {
    pub fn get_auth_header(&self) -> String {
        let creds = format!("{}:{}", self.username, self.password);
        let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        format!("Basic {b64}")
    }

    pub fn start(&mut self, xml: &str, connection_id: ConnectionId) -> TrySend {
        self.http_builder.with_auth_header(self.get_auth_header());
        let request = self.http_builder.post(HttpBody::Xml(xml.to_owned()));
        TrySend::JustSend {
            request,
            conn_id: connection_id,
        }
    }
}

impl AuthSequence {
    pub fn new(
        cfg: &AuthSequenceConfig,
        http: HttpBuilder,
        channel_binding: Option<Vec<u8>>,
    ) -> Result<Self, PwshCoreError> {
        match &cfg.authenticator_config {
            AuthenticatorConfig::Sspi(sspi) => {
                let sspi_auth = SspiAuthSequence::new(
                    sspi.clone(),
                    cfg.require_sspi_sealing,
                    http,
                    channel_binding,
                )?;
                Ok(Self::Sspi(sspi_auth))
            }
            AuthenticatorConfig::Basic { username, password } => {
                Ok(Self::Basic(BasicAuthSequence {
                    username: username.clone(),
                    password: password.clone(),
                    http_builder: http,
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::{
        Scheme, authenticator::SecContextInit, config::KerberosConfig, http::ServerAddress,
    };
    use crate::credentials::{ClientAuthIdentity, ClientUserName};

    #[test]
    fn negotiate_falls_back_to_ntlm_when_kdc_request_fails() {
        let sspi_auth_config = SspiAuthConfig::Negotiate {
            target: "server.example.com".to_owned(),
            identity: ClientAuthIdentity::new(
                ClientUserName::new_upn("user", "example.com").unwrap(),
                "password".to_owned(),
            ),
            kerberos_config: Some(KerberosConfig {
                kdc_url: Some("http://127.0.0.1:1/KdcProxy".parse().unwrap()),
                client_computer_name: "client".to_owned(),
            }),
        };
        let http_builder = HttpBuilder::new(
            ServerAddress::parse("server.example.com").unwrap(),
            5985,
            Scheme::Http,
        );
        let mut sequence =
            SspiAuthSequence::new(sspi_auth_config, true, http_builder, None).unwrap();

        let init: SecContextInit = {
            let mut holder = SecurityContextBuilderHolder::new();
            let SecContextMaybeInit::RunGenerator {
                generator_holder, ..
            } = sequence.try_init_sec_context(None, &mut holder).unwrap()
            else {
                panic!("Negotiate with a KDC URL must ask for a KDC request first");
            };

            match SspiAuthSequence::resume(generator_holder, Err("connection refused")).unwrap() {
                SecContextMaybeInit::Initialized(init) => init,
                SecContextMaybeInit::RunGenerator { .. } => {
                    panic!("NTLM fallback must not ask for another KDC request")
                }
            }
        };

        let SecCtxInited::Continue(request) = sequence
            .process_initialized_sec_context(&init, None)
            .unwrap()
        else {
            panic!("the first NTLM leg must send a token to the server");
        };
        let (_, authorization) = request
            .headers
            .iter()
            .find(|(name, _)| name == "Authorization")
            .unwrap();
        let token = base64::engine::general_purpose::STANDARD
            .decode(authorization.strip_prefix("Negotiate ").unwrap())
            .unwrap();
        assert!(token.windows(8).any(|window| window == b"NTLMSSP\0"));
    }
}
