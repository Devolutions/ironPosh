use crate::connection::HttpClient;
use ironposh_client_core::connector::http::{HttpBody, HttpRequest, HttpResponse};
use std::{
    collections::HashMap,
    io::Read,
    sync::{Arc, Mutex},
};
use tracing::{debug, error, info, info_span, instrument};
use ureq::{
    http,
    tls::{RootCerts, TlsConfig, TlsProvider},
};

/// Decide how to read the body based on Content-Type.
fn determine_body_type_from_headers(
    headers: &[(String, String)],
) -> fn(&mut ureq::Body) -> Result<HttpBody, anyhow::Error> {
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map_or_else(String::new, |(_, v)| v.to_lowercase());

    if content_type.contains("multipart/encrypted") {
        |body| {
            debug!("reading encrypted response as binary data");
            let mut bytes = Vec::new();
            body.as_reader().read_to_end(&mut bytes).map_err(|e| {
                error!(error=%e, "failed to read binary response body");
                anyhow::Error::from(e)
            })?;
            Ok(HttpBody::Encrypted(bytes))
        }
    } else if content_type.contains("application/soap+xml") {
        |body| {
            debug!("reading XML response as text");
            let text = body.read_to_string().map_err(|e| {
                error!(error=%e, "failed to read XML response body");
                anyhow::Error::from(e)
            })?;
            Ok(HttpBody::Xml(text))
        }
    } else {
        |body| {
            debug!("reading response as text");
            let text = body.read_to_string().map_err(|e| {
                error!(error=%e, "failed to read text response body");
                anyhow::Error::from(e)
            })?;
            Ok(HttpBody::Text(text))
        }
    }
}

/// ureq-based implementation that maintains one Agent per `connection_id`.
#[derive(Clone)]
pub struct UreqHttpClient {
    agents: Arc<Mutex<HashMap<u32, ureq::Agent>>>,
    connect_timeout: std::time::Duration,
    read_timeout: std::time::Duration,
}

impl UreqHttpClient {
    pub fn new() -> Self {
        info!(
            connect_timeout_secs = 30,
            read_timeout_secs = 60,
            "initializing UreqHttpClient with connection pooling"
        );
        Self {
            agents: Arc::new(Mutex::new(HashMap::new())),
            connect_timeout: std::time::Duration::from_secs(30),
            read_timeout: std::time::Duration::from_mins(1),
        }
    }

    #[instrument(level = "debug", skip(self), fields(conn_id))]
    fn get_or_create_agent(&self, conn_id: u32) -> ureq::Agent {
        let mut map = self.agents.lock().unwrap();
        if let Some(a) = map.get(&conn_id) {
            info!(conn_id, "reusing existing HTTP agent for connection");
            return a.clone();
        }
        // New per-connection agent (isolates connection pooling to this conn_id)
        info!(
            conn_id,
            total_agents = map.len(),
            "creating new HTTP agent for connection"
        );
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .timeout_connect(Some(self.connect_timeout))
            .timeout_recv_response(Some(self.read_timeout))
            .timeout_recv_body(Some(self.read_timeout))
            // Non-2xx responses (e.g. 401 auth challenges) are regular responses here.
            .http_status_as_error(false)
            .build()
            .into();
        map.insert(conn_id, agent.clone());
        info!(
            conn_id,
            total_agents = map.len(),
            "HTTP agent created and cached"
        );
        agent
    }

    fn make_request_with_agent(
        &self,
        agent: &ureq::Agent,
        request: &HttpRequest,
        conn_id: u32,
    ) -> Result<HttpResponse, anyhow::Error> {
        let span = info_span!("http.request", conn_id, method=?request.method, url=%request.url);
        let _enter = span.enter();

        let agent_pool_size = self.agents.lock().unwrap().len();
        info!(agent_pool_size, "sending request with pooled agent");

        // Build method
        let method = match request.method {
            ironposh_client_core::connector::http::Method::Post => http::Method::POST,
            ironposh_client_core::connector::http::Method::Get => http::Method::GET,
            ironposh_client_core::connector::http::Method::Put => http::Method::PUT,
            ironposh_client_core::connector::http::Method::Delete => http::Method::DELETE,
        };
        let mut builder = http::Request::builder()
            .method(method)
            .uri(request.url.as_str());

        // Headers
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        // We want persistent connection behavior per conn_id
        builder = builder.header("Connection", "Keep-Alive");

        // Cookies if present
        if let Some(cookie) = &request.cookie {
            builder = builder.header("Cookie", cookie.as_str());
        }

        debug!(
            headers_count = request.headers.len(),
            has_cookie = request.cookie.is_some(),
            "request configured"
        );

        // Send
        let resp_res = if let Some(body) = &request.body {
            debug!(body_length = body.len(), "sending with body");
            match body {
                HttpBody::Encrypted(bytes) => agent.run(builder.body(bytes.as_slice())?),
                _ => agent.run(builder.body(body.as_str()?)?),
            }
        } else {
            debug!("sending without body");
            agent.run(builder.body(())?)
        };

        // Read response
        let (status_code, headers, response_body) = match resp_res {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let headers: Vec<(String, String)> = resp
                    .headers()
                    .iter()
                    .filter_map(|(n, v)| {
                        v.to_str()
                            .ok()
                            .map(|v| (n.as_str().to_owned(), v.to_owned()))
                    })
                    .collect();

                let rdr = determine_body_type_from_headers(&headers);
                let body = if status < 400 {
                    rdr(resp.body_mut())?
                } else {
                    debug!(status, "received status response");
                    rdr(resp.body_mut()).unwrap_or(HttpBody::Text(String::new()))
                };
                (status, headers, body)
            }
            Err(e) => {
                error!(error=%e, "request failed");
                return Err(e.into());
            }
        };

        info!(
            status_code,
            response_body_length = response_body.len(),
            "response received"
        );

        Ok(HttpResponse {
            status_code,
            headers,
            body: response_body,
            // The sync (ureq) transport does not surface the peer certificate;
            // channel binding (EPA) is therefore unavailable on this client.
            peer_cert_der: None,
        })
    }
}

impl HttpClient for UreqHttpClient {
    #[instrument(
        name = "http_client.send_request",
        level = "info",
        skip(self, try_send),
        err
    )]
    fn send_request(
        &self,
        try_send: ironposh_client_core::connector::connection_pool::TrySend,
    ) -> Result<ironposh_client_core::connector::http::HttpResponseTargeted, anyhow::Error> {
        use crate::kerberos::send_packet;
        use anyhow::Context;
        use ironposh_client_core::connector::{
            auth_sequence::SspiAuthSequence,
            authenticator::SecContextMaybeInit,
            connection_pool::{SecContextInited, TrySend},
            http::{HttpRequestAction, HttpResponseTargeted},
        };

        match try_send {
            // === Simple path: already have an idle, encrypted channel ===
            TrySend::JustSend { request, conn_id } => {
                info!(conn_id = conn_id.inner(), "sending on existing connection");
                let agent = self.get_or_create_agent(conn_id.inner());
                let resp = self.make_request_with_agent(&agent, &request, conn_id.inner())?;
                // No provider attached on steady-state sends
                Ok(HttpResponseTargeted::new(resp, conn_id, None))
            }

            // === Auth path: drive the per-connection FSM, then send first sealed request ===
            TrySend::AuthNeeded { mut auth_sequence } => {
                info!("starting authentication sequence");
                let mut auth_response: Option<ironposh_client_core::connector::http::HttpResponse> =
                    None;

                loop {
                    // 1) Initialize security context (may require KDC generator)
                    let (seq, mut holder) = auth_sequence.prepare();
                    let init =
                        match seq.try_init_sec_context(auth_response.as_ref(), &mut holder)? {
                            SecContextMaybeInit::Initialized(sec) => sec,
                            SecContextMaybeInit::RunGenerator {
                                mut packet,
                                mut generator_holder,
                            } => {
                                info!("running generator for KDC communication");
                                loop {
                                    let kdc_resp = send_packet(packet).context(
                                        "failed to send packet to KDC during authentication",
                                    )?;
                                    match SspiAuthSequence::resume(generator_holder, kdc_resp)? {
                                        SecContextMaybeInit::RunGenerator {
                                            packet: p2,
                                            generator_holder: g2,
                                        } => {
                                            packet = p2;
                                            generator_holder = g2;
                                        }
                                        SecContextMaybeInit::Initialized(sec) => break sec,
                                    }
                                }
                            }
                        };

                    // Capture conn id before the sequence is consumed (the
                    // AlreadyComplete path below has no outgoing request).
                    let conn_id_for_complete = auth_sequence.conn_id;

                    // 2) Process initialized context → Continue (another token),
                    //    SendRequest (final), or AlreadyComplete (HTTPS-unsealed: the
                    //    operation already rode the auth legs, so the last auth
                    //    response IS the operation response).
                    match auth_sequence.process_sec_ctx_init(&init)? {
                        SecContextInited::Continue { request, sequence } => {
                            info!("continuing authentication sequence");
                            // send challenge-response step on the same conn_id
                            let HttpRequestAction {
                                connection_id,
                                request,
                            } = request;
                            let agent = self.get_or_create_agent(connection_id.inner());
                            let resp = self.make_request_with_agent(
                                &agent,
                                &request,
                                connection_id.inner(),
                            )?;
                            auth_response = Some(resp); // feed back into try_init_sec_context
                            auth_sequence = sequence; // keep looping
                        }

                        SecContextInited::SendRequest {
                            request,
                            authenticated_http_channel_cert,
                        } => {
                            info!(
                                "authentication sequence complete, sending final encrypted request"
                            );
                            // We have: (a) the final encrypted HttpRequest to send, and
                            // (b) the EncryptionProvider to INSTALL on this conn_id for the *response*.
                            let HttpRequestAction {
                                connection_id,
                                request,
                            } = request;

                            // 3) Send the final (sealed) request
                            let agent = self.get_or_create_agent(connection_id.inner());
                            let resp = self.make_request_with_agent(
                                &agent,
                                &request,
                                connection_id.inner(),
                            )?;

                            // 4) Return targeted response WITH the provider attached.
                            //    Pool::accept will install it on PreAuth and decrypt the body.
                            info!("authentication sequence successful");
                            return Ok(HttpResponseTargeted::new(
                                resp,
                                connection_id,
                                Some(authenticated_http_channel_cert),
                            ));
                        }
                        // HTTPS-unsealed: the operation SOAP already rode the auth
                        // challenge legs and the server processed it, so there is no
                        // separate request to send — the last auth response is the
                        // operation response. (EPA channel binding is unavailable on the
                        // ureq transport, so this only works against servers that do not
                        // enforce Extended Protection.)
                        SecContextInited::AlreadyComplete {
                            authenticated_http_channel_cert,
                        } => {
                            info!(
                                "authentication sequence complete; operation rode the auth legs (HTTPS)"
                            );
                            let resp = auth_response.expect(
                                "HTTPS auth completes via the legs, which always yield a response",
                            );
                            return Ok(HttpResponseTargeted::new(
                                resp,
                                conn_id_for_complete,
                                Some(authenticated_http_channel_cert),
                            ));
                        }
                    }
                }
            }
        }
    }
}
