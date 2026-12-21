//! One authorized login per import or renewal. Each candidate gets a fresh
//! cookie context. Only a verified session can replace the saved session.
use super::{
    accounts::valid_authorization,
    bloks::{self, Reply},
    client::Private,
    credentials::{Credentials, cookie_session, totp, totp_key},
    device::{self, APP_ID, Device},
    response::{check_login, login_error, throttle},
    session::{API, BOOTSTRAP, State},
};
use crate::{
    Error, Result,
    net::{self, header},
    platform::text,
};
use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Payload},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::Utc;
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use rand::{RngCore, rngs::OsRng};
use reqwest::{
    Url,
    header::{HeaderMap, HeaderValue},
};
use rsa::{Pkcs1v15Encrypt, RsaPublicKey, pkcs8::DecodePublicKey, traits::PublicKeyParts};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;
use zeroize::Zeroizing;

const VERSION: &str = "1dad8c6870f627b89627678d48ae07b89573dd4beb9cce4e6c7b4c56e60bf78d";
const PROCESS: &str = "com.bloks.www.bloks.caa.login.process_client_data_and_redirect";
const OAUTH: &str = "com.bloks.www.caa.login.oauth.token.fetch.async";
const PASSWORD: &str = "com.bloks.www.bloks.caa.login.async.send_login_request";
const DOCUMENT: &str = "124930351917786857261002920888";

#[derive(Clone)]
pub struct Endpoints {
    pub api: String,
    pub bootstrap: String,
    pub probe: String,
}
impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: API.into(),
            bootstrap: BOOTSTRAP.into(),
            probe: "https://api.ipify.org?format=json".into(),
        }
    }
}

pub fn private_client(
    proxy: &str,
    connections: usize,
    timeout: Duration,
) -> Result<net::Transport> {
    let builder = net::client_builder_raw(proxy, connections)?.timeout(timeout);
    // The private API requires HTTP/2 and TLS 1.3. Certificate and hostname
    // verification are always enabled. Redirects are disabled in net.
    static IG_PROVIDER: std::sync::LazyLock<Arc<rustls::crypto::CryptoProvider>> =
        std::sync::LazyLock::new(|| {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider
                .cipher_suites
                .retain(|s| s.suite() == rustls::CipherSuite::TLS13_AES_128_GCM_SHA256);
            Arc::new(provider)
        });
    let mut config = rustls::ClientConfig::builder_with_provider(IG_PROVIDER.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| Error::internal())?
        .with_root_certificates(net::root_certs())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(net::Transport::new(
        builder.use_preconfigured_tls(config).build()?,
        connections,
    ))
}

fn encrypt(password: &str, encoded: &str, id: u8, now: i64) -> Result<String> {
    let invalid = || login_error("invalid_login_key");
    let pem = STANDARD.decode(encoded).map_err(|_| invalid())?;
    let key = RsaPublicKey::from_public_key_pem(std::str::from_utf8(&pem).map_err(|_| invalid())?)
        .map_err(|_| invalid())?;
    if !(256..=8192).contains(&key.size()) {
        return Err(invalid());
    }
    let mut secret = Zeroizing::new([0u8; 32]);
    let mut iv = [0u8; 12];
    OsRng.fill_bytes(&mut *secret);
    OsRng.fill_bytes(&mut iv);
    let wrapped = key
        .encrypt(&mut OsRng, Pkcs1v15Encrypt, &*secret)
        .map_err(|_| invalid())?;
    let cipher = Aes256Gcm::new_from_slice(&*secret).map_err(|_| invalid())?;
    let encrypted = cipher
        .encrypt(
            (&iv).into(),
            Payload {
                msg: password.as_bytes(),
                aad: now.to_string().as_bytes(),
            },
        )
        .map_err(|_| invalid())?;
    let mut envelope = Vec::with_capacity(16 + wrapped.len() + encrypted.len());
    envelope.extend([1, id]);
    envelope.extend(iv);
    envelope.extend((wrapped.len() as u16).to_le_bytes());
    envelope.extend(wrapped);
    let (data, tag) = encrypted.split_at(encrypted.len() - 16);
    envelope.extend(tag);
    envelope.extend(data);
    Ok(format!(
        "#PWD_INSTAGRAM:4:{now}:{}",
        STANDARD.encode(envelope)
    ))
}

pub(super) enum SessionOrigin {
    BrowserCookies,
    Password,
}

impl SessionOrigin {
    /// Browser credentials may only be saved with the session they verified.
    pub(super) fn retained_cookies(self, input: Option<Value>) -> Option<Arc<Value>> {
        match self {
            Self::BrowserCookies => input.map(Arc::new),
            Self::Password => None,
        }
    }
}

pub struct Verified {
    pub auth: String,
    pub username: String,
    pub user_id: String,
    pub device: Device,
    pub state: State,
    pub(super) origin: SessionOrigin,
}

pub async fn authenticate(
    client: Private<'_>,
    endpoints: &Endpoints,
    c: &Credentials,
    saved: Option<&Device>,
) -> Result<Verified> {
    tokio::time::timeout(Duration::from_secs(90), async {
        let device = match saved {
            Some(d) => d.clone(),
            None => Device::new(&c.device_profile)?,
        };
        let mut expected = None;
        if let Some(cookies) = &c.cookies {
            let (_, id) = cookie_session(cookies, true)?;
            match cookie_session(cookies, false) {
                Ok((auth, _)) => {
                    match verify(
                        client,
                        endpoints,
                        auth,
                        device.clone(),
                        State::default(),
                        SessionOrigin::BrowserCookies,
                    )
                    .await
                    {
                        Ok(v) if v.user_id == id => return Ok(v),
                        Ok(_) => return Err(login_error("session_check_failed")),
                        Err(e)
                            if e.code == "session_expired"
                                && !c.password.is_empty()
                                && e.cooldown.is_none() => {}
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if c.password.is_empty() => return Err(e),
                _ => {}
            }
            expected = Some(id);
        }
        let mut session = Login::new(client, endpoints, device);
        let auth = session.password(c).await?;
        let verified = verify(
            client,
            endpoints,
            auth,
            session.device,
            session.state,
            SessionOrigin::Password,
        )
        .await?;
        if expected.is_some_and(|id| id != verified.user_id) {
            return Err(login_error("session_check_failed"));
        }
        Ok(verified)
    })
    .await
    .map_err(|_| login_error("upstream_network_error"))?
}

async fn verify(
    client: Private<'_>,
    endpoints: &Endpoints,
    auth: String,
    device: Device,
    mut state: State,
    origin: SessionOrigin,
) -> Result<Verified> {
    let invalid = || login_error("session_check_failed");
    let url = Url::parse(&format!(
        "{}/api/v1/accounts/current_user/?edit=true",
        endpoints.api
    ))
    .map_err(|_| invalid())?;
    let mut headers = device::headers(Some(&device));
    state.apply(&url, &mut headers);
    let response = client
        .http
        .send(|c| {
            c.get(url.clone())
                .headers(headers)
                .header("authorization", &auth)
        })
        .await
        .map_err(|_| invalid())?;
    let status = response.status().as_u16();
    let h = response.headers().clone();
    state.observe(&url, &h);
    if status >= 500 {
        return Err(invalid());
    }
    let fail = || {
        if status == 429 {
            throttle(&h)
        } else {
            invalid()
        }
    };
    let bytes = client.read(response).await.map_err(|_| fail())?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| fail())?;
    check_login(&v, status, &h)?;
    let username = v["user"]["username"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    let user_id = text(&v["user"]["pk"]);
    if status != 200
        || v["status"] != "ok"
        || user_id.is_empty()
        || !user_id.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    Ok(Verified {
        auth,
        username: username.to_lowercase(),
        user_id,
        device,
        state,
        origin,
    })
}

enum Challenge<'a> {
    None,
    TwoStep(String),
    Totp(&'a str),
}

impl<'a> Challenge<'a> {
    fn from_reply(reply: &'a Reply) -> Result<Self> {
        if !matches!(reply.status, 200 | 400) {
            return Ok(Self::None);
        }
        if let Some(context) = bloks::two_step(&reply.value) {
            return Ok(Self::TwoStep(context));
        }
        if reply.value["two_factor_required"] != true {
            return Ok(Self::None);
        }
        let info = &reply.value["two_factor_info"];
        if info["totp_two_factor_on"] != true {
            return Err(login_error("unsupported_two_factor"));
        }
        info["two_factor_identifier"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(Self::Totp)
            .ok_or_else(|| login_error("unsupported_two_factor"))
    }
}

struct Login<'a> {
    client: Private<'a>,
    endpoints: &'a Endpoints,
    device: Device,
    state: State,
    waterfall: Uuid,
    pigeon: String,
    proof: String,
    nonce: String,
    context: String,
}

fn signed(v: Value) -> Value {
    json!({"signed_body":format!("SIGNATURE.{v}")})
}
fn network_info() -> Value {
    json!({"active_subscriptions_info":null,"default_subscription_info":null,"is_airplane_mode":0,
        "is_active_network_cellular":0,"is_device_sms_capable":1,"sim_count":0,"is_wifi":1})
}
impl<'a> Login<'a> {
    fn new(client: Private<'a>, endpoints: &'a Endpoints, device: Device) -> Self {
        Self {
            client,
            endpoints,
            device,
            state: State::default(),
            waterfall: Uuid::new_v4(),
            pigeon: format!("UFS-{}-1", Uuid::new_v4()),
            proof: String::new(),
            nonce: String::new(),
            context: String::new(),
        }
    }
    fn headers(&self) -> HeaderMap {
        let mut h = device::headers(Some(&self.device));
        for (k, v) in [
            ("x-ig-app-locale", "en_US"),
            ("x-ig-device-locale", "en_US"),
            ("x-ig-mapped-locale", "en_US"),
            ("x-bloks-version-id", VERSION),
            ("x-ig-capabilities", "3brTv10="),
            ("x-ig-connection-type", "WIFI"),
            ("x-ig-timezone-offset", "0"),
            ("x-ig-www-claim", "0"),
            ("ig-intended-user-id", "0"),
            ("x-bloks-is-layout-rtl", "false"),
            ("x-ig-bandwidth-speed-kbps", "-1.000"),
            ("x-ig-bandwidth-totalbytes-b", "0"),
            ("x-ig-bandwidth-totaltime-ms", "0"),
            ("accept-language", "en-US"),
            ("priority", "u=3"),
            ("x-tigon-is-retry", "False"),
            ("x-fb-client-ip", "True"),
            ("x-fb-server-cluster", "True"),
            (
                "content-type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            ),
        ] {
            h.insert(k, HeaderValue::from_static(v));
        }
        h.insert("x-pigeon-session-id", self.pigeon.parse().unwrap());
        h.insert(
            "x-pigeon-rawclienttime",
            format!("{:.3}", Utc::now().timestamp_millis() as f64 / 1000.)
                .parse()
                .unwrap(),
        );
        if !self.proof.is_empty() {
            h.insert("x-meta-usdid", self.proof.parse().unwrap());
        }
        h
    }

    async fn post(
        &mut self,
        bootstrap: bool,
        path: &str,
        form: Value,
        extra: HeaderMap,
    ) -> Result<Reply> {
        let origin = if bootstrap {
            &self.endpoints.bootstrap
        } else {
            &self.endpoints.api
        };
        let url = Url::parse(&format!("{origin}{path}"))
            .map_err(|_| login_error("invalid_login_request"))?;
        let mut h = self.headers();
        self.state.apply(&url, &mut h);
        h.extend(extra);
        let res = self
            .client
            .http
            .send(|c| c.post(url.clone()).headers(h).form(&form))
            .await
            .map_err(|_| login_error("upstream_network_error"))?;
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        self.state.observe(&url, &headers);
        if status >= 500 {
            return Err(login_error("upstream_server_error"));
        }
        let fail = || {
            if status == 429 {
                throttle(&headers)
            } else {
                login_error("invalid_login_response")
            }
        };
        let raw = self.client.read(res).await.map_err(|_| fail())?;
        let reply = Reply::parse(status, headers.clone(), &raw).map_err(|_| fail())?;
        self.state.observe(&url, &reply.headers);
        check_login(&reply.value, status, &reply.headers)?;
        Ok(reply)
    }
    async fn bloks(&mut self, kind: &str, action: &str, params: Value) -> Result<Reply> {
        let form = json!({"params":params.to_string(),"bk_client_context":json!({"bloks_version":VERSION,"styles_id":"instagram"}).to_string(),"bloks_versioning_id":VERSION});
        let mut h = HeaderMap::new();
        h.insert(
            "x-fb-friendly-name",
            format!("IgApi: bloks/{kind}/{action}/").parse().unwrap(),
        );
        h.insert(
            "x-ig-bloks-serialize-payload",
            HeaderValue::from_static("true"),
        );
        if action == PASSWORD {
            let value = json!({"attestation":[{"version":2,"type":"keystore","errors":[-1013],"challenge_nonce":self.nonce,"signed_nonce":"","key_hash":""}]});
            h.insert(
                "x-ig-attest-params",
                value
                    .to_string()
                    .parse()
                    .map_err(|_| login_error("invalid_login_request"))?,
            );
        }
        self.post(
            action == PROCESS,
            &format!("/api/v1/bloks/{kind}/{action}/"),
            form,
            h,
        )
        .await
    }
    async fn register(&mut self) -> Result<()> {
        let key = SigningKey::random(&mut OsRng);
        let public = key
            .verifying_key()
            .to_public_key_der()
            .map_err(|_| login_error("device_registration_failed"))?;
        let b64 = |s: String| URL_SAFE_NO_PAD.encode(s);
        let sign = |s: &str| {
            let sig: Signature = key.sign(s.as_bytes());
            URL_SAFE_NO_PAD.encode(sig.to_der())
        };
        let id = Uuid::new_v4();
        let mut kid = [0u8; 32];
        OsRng.fill_bytes(&mut kid);
        let now = Utc::now().timestamp();
        let payload=b64(json!({"sub":id,"iat":now,"aud":APP_ID,"exp":now+3600,"pub":STANDARD.encode(public),"alg":"ES256"}).to_string());
        let protected=b64(json!({"typ":"JWT","alg":"ES256","kid":URL_SAFE_NO_PAD.encode(kid),"aid":APP_ID,"ver":"1"}).to_string());
        let sig = sign(&format!("{protected}.{payload}"));
        let token = b64(
            json!({"payload":payload,"signatures":[{"protected":protected,"signature":sig}]})
                .to_string(),
        );
        let prefix = format!("{id}.{}", now + 3600);
        self.proof = format!("{prefix}.{}", sign(&prefix));
        let variables = json!({"input":{"usdid_token":{"sensitive_string_value":token},"fdid":{"sensitive_string_value":self.device.family_device_id}}});
        let form = json!({"method":"post","pretty":"false","format":"json","server_timestamps":"true","locale":"user",
            "fb_api_req_friendly_name":"IGUSDIDRegistrationMutation","enable_canonical_naming":"true",
            "enable_canonical_variable_overrides":"true","enable_canonical_naming_ambiguous_type_prefixing":"true",
            "variables":variables.to_string(),"purpose":"fetch","client_doc_id":DOCUMENT});
        let mut h = HeaderMap::new();
        h.insert(
            "x-fb-friendly-name",
            HeaderValue::from_static("IGUSDIDRegistrationMutation"),
        );
        h.insert("x-client-doc-id", HeaderValue::from_static(DOCUMENT));
        h.insert(
            "x-root-field-name",
            HeaderValue::from_static("usdid_registration"),
        );
        h.insert(
            "x-graphql-client-library",
            HeaderValue::from_static("pando"),
        );
        let reply = self.post(true, "/graphql_www", form, h).await?.ok()?;
        if !reply.value["data"].as_object().is_some_and(|m| {
            m.iter()
                .any(|(k, v)| k.contains("usdid_registration") && v["success"] == true)
        }) {
            return Err(login_error("device_registration_failed"));
        }
        Ok(())
    }
    async fn prepare(&mut self, username: &str) -> Result<(String, u8)> {
        let form = signed(
            json!({"device_id":self.device.device_id,"unit_id":self.device.device_id,"unit_type":"2","api_version":"10",
            "fetch_type":"SYNC_FULL","fetch_mode":"CONFIG_SYNC_ONLY","bool_opt_policy":"0"}),
        );
        let r = self
            .post(
                false,
                "/api/v1/launcher/mobileconfig/",
                form,
                HeaderMap::new(),
            )
            .await?
            .ok()?;
        let id = header(&r.headers, "ig-set-password-encryption-key-id")
            .parse()
            .map_err(|_| login_error("invalid_login_key"))?;
        let key = header(&r.headers, "ig-set-password-encryption-pub-key").to_owned();
        if self.state.mid.is_empty() || key.is_empty() {
            return Err(login_error("invalid_login_key"));
        }
        self.register().await?;
        let form = json!({"app_scoped_device_id":self.device.device_id,"key_hash":""});
        let r = self
            .post(
                true,
                "/api/v1/attestation/create_android_keystore/",
                form,
                HeaderMap::new(),
            )
            .await?
            .ok()?;
        self.nonce = r.value["challenge_nonce"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| login_error("missing_login_context"))?
            .into();
        let params = json!({
            "is_from_logged_out":true,"logged_out_user":"","qpl_join_id":null,"family_device_id":self.device.family_device_id,
            "device_id":self.device.android_id,"offline_experiment_group":"caa_iteration_v3_perf_ig_4","waterfall_id":self.waterfall,
            "logout_source":"","show_internal_settings":false,"last_auto_login_time":0,"disable_auto_login":true,
            "qe_device_id":self.device.device_id,"use_auto_login_interstitial":true,"disable_recursive_auto_login_interstitial":true,
            "auto_login_interstitial_experiment_group_name":"","is_from_logged_in_switcher":false,"switcher_logged_in_uid":"",
            "account_list":[],"blocked_uid":[],"INTERNAL_INFRA_THEME":"THREE_NEUTRAL_GRAY","layered_homepage_experiment_group":"Deploy: Not in Experiment",
            "launched_url":"","sim_phone_numbers":[],"is_from_registration_reminder":false});
        let r = self.bloks("async_action", PROCESS, params).await?.ok()?;
        self.context =
            bloks::access_context(&r.value).ok_or_else(|| login_error("missing_login_context"))?;
        let params = json!({"client_input_params":{"username_input":username,"si_device_param_network_info":network_info(),"aac":self.context,
            "lois_settings":{"lois_token":""},"cloud_trust_token":null,"zero_balance_state":"","network_bssid":null},"server_params":self.server_params()});
        self.bloks("async_action", OAUTH, params).await?.ok()?;
        Ok((key, id))
    }
    fn server_params(&self) -> Value {
        json!({"is_from_logged_out":1,"layered_homepage_experiment_group":"Deploy: Not in Experiment","device_id":self.device.android_id,
            "login_surface":"login_home","waterfall_id":self.waterfall,"INTERNAL__latency_qpl_instance_id":Utc::now().timestamp_millis(),
            "is_platform_login":0,"login_entry_point":"logged_out","INTERNAL__latency_qpl_marker_id":36707139,
            "family_device_id":self.device.family_device_id,"offline_experiment_group":"caa_iteration_v3_perf_ig_4",
            "access_flow_version":"pre_mt_behavior","is_from_logged_in_switcher":0,"qe_device_id":self.device.device_id})
    }
    fn login_params(&self, c: &Credentials, password: String) -> Value {
        let client = json!({
            "blocked_uids":[],"aac":self.context,"sim_phones":[],"aymh_accounts":[],"network_bssid":null,"secure_family_device_id":"",
            "has_granted_read_contacts_permissions":0,"auth_secure_device_id":"","has_whatsapp_installed":0,
            "si_device_param_network_info":network_info(),"password":password,"sso_token_map_json_string":"","block_store_machine_id":"",
            "ig_vetted_device_nonces":null,"cloud_trust_token":null,"event_flow":"login_manual",
            "password_contains_non_ascii":(!c.password.is_ascii()).to_string(),"client_known_key_hash":"","sso_accounts_auth_data":[],
            "encrypted_msisdn":"","has_granted_read_phone_permissions":0,"app_manager_id":"","should_show_nested_nta_from_aymh":0,
            "device_id":self.device.android_id,"zero_balance_state":"","login_attempt_count":1,"machine_id":self.state.mid,
            "flash_call_permission_status":{"READ_PHONE_STATE":"DENIED","READ_CALL_LOG":"DENIED","ANSWER_PHONE_CALLS":"DENIED"},
            "accounts_list":[],"gms_incoming_call_retriever_eligibility":"eligible","family_device_id":self.device.family_device_id,
            "fb_ig_device_id":[],"device_emails":[],"try_num":1,"lois_settings":{"lois_token":""},"event_step":"home_page",
            "headers_infra_flow_id":"","openid_tokens":{},"contact_point":c.username
        });
        let input = format!("{}ig", &Uuid::new_v4().simple().to_string()[..4]);
        let mut server = self.server_params();
        let extra = json!({
            "should_trigger_override_login_2fa_action":0,"should_trigger_override_login_success_action":0,"login_credential_type":"none",
            "server_login_source":"login","two_step_login_type":"one_step_login","login_source":"Login","is_from_aymh":0,
            "is_from_landing_page":0,"left_nav_button_action":"NONE","password_text_input_id":format!("{input}:82"),
            "is_from_empty_password":0,"is_from_msplit_fallback":0,"ar_event_source":"login_home_page","username_text_input_id":format!("{input}:81"),
            "reg_flow_source":"login_home_native_integration_point","is_caa_perf_enabled":1,"credential_type":"password",
            "is_from_password_entry_page":0,"caller":"gslr","is_from_assistive_id":0
        });
        let Value::Object(m) = extra else {
            unreachable!()
        };
        server.as_object_mut().unwrap().extend(m);
        json!({"client_input_params":client,"server_params":server})
    }
    async fn password(&mut self, c: &Credentials) -> Result<String> {
        let totp_secret = if c.totp_secret.is_empty() {
            None
        } else {
            Some(totp_key(&c.totp_secret).map_err(|_| login_error("invalid_totp_secret"))?)
        };
        let (key, id) = self.prepare(&c.username).await?;
        let encrypted = encrypt(&c.password, &key, id, Utc::now().timestamp())?;
        let reply = self
            .bloks("async_action", PASSWORD, self.login_params(c, encrypted))
            .await?;
        let key = || {
            totp_secret
                .as_ref()
                .ok_or_else(|| login_error("unsupported_two_factor"))
        };
        let r = match Challenge::from_reply(&reply)? {
            Challenge::None => reply,
            Challenge::TwoStep(context) => self.two_step(context, key()?).await?,
            Challenge::Totp(id) => {
                let form = signed(json!({
                    "username": c.username,
                    "verification_method": "3",
                    "two_factor_identifier": id,
                    "device_id": self.device.android_id,
                    "phone_id": self.device.family_device_id,
                    "guid": self.device.device_id,
                    "verification_code": totp(key()?, Utc::now().timestamp()),
                    "trust_this_device": "0",
                }));
                self.post(
                    false,
                    "/api/v1/accounts/two_factor_login/",
                    form,
                    HeaderMap::new(),
                )
                .await?
            }
        };
        let r = r.ok()?;
        let mut auth = header(&r.headers, "ig-set-authorization").trim().to_owned();
        if auth.starts_with("IGT:2:") {
            auth.insert_str(0, "Bearer ");
        }
        if !valid_authorization(&auth) {
            return Err(login_error("login_session_not_returned"));
        }
        Ok(auth)
    }

    async fn two_step(&mut self, context: String, key: &[u8]) -> Result<Reply> {
        let mut server = json!({"should_fallback_to_sms":0,"device_id":self.device.android_id,"two_step_verification_context":context,"flow_source":"two_factor_login"});
        let mut entry = server.clone();
        entry["family_device_id"] = json!(self.device.family_device_id);
        self.bloks("apps",bloks::ENTRY,json!({"client_input_params":{"device_id":self.device.android_id,"is_whatsapp_installed":0,"machine_id":self.state.mid},"server_params":entry})).await?.ok()?;
        self.bloks(
            "apps",
            "com.bloks.www.two_step_verification.method_picker",
            json!({"client_input_params":{"is_whatsapp_installed":0},"server_params":server}),
        )
        .await?
        .ok()?;
        server["spectra_reg_login_data"] = Value::Null;
        self.bloks("async_action","com.bloks.www.two_step_verification.method_picker.navigation.async",json!({"client_input_params":{"selected_method":"totp","cloud_trust_token":null,"network_bssid":null},"server_params":server})).await?.ok()?;
        server["challenge"] = json!("totp");
        self.bloks("async_action","com.bloks.www.two_step_verification.verify_code.async",json!({"client_input_params":{
            "auth_secure_device_id":"","block_store_machine_id":"","code":totp(key,Utc::now().timestamp()),
            "should_trust_device":1,"family_device_id":self.device.family_device_id,"device_id":self.device.android_id,
            "cloud_trust_token":null,"network_bssid":null,"machine_id":self.state.mid},"server_params":server})).await
    }
}
#[cfg(test)]
#[path = "login_tests.rs"]
mod tests;
