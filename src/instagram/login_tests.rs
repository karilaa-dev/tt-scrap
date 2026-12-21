use super::*;
use crate::test_support::Server;
use axum::{Router, body::Bytes, http::Uri, response::IntoResponse};
use rsa::{RsaPrivateKey, pkcs8::LineEnding};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};

fn assert_envelope(key: &RsaPrivateKey, blob: &str) {
    let tokens = blob.split(':').collect::<Vec<_>>();
    assert_eq!(&tokens[..2], ["#PWD_INSTAGRAM", "4"]);
    let data = STANDARD.decode(tokens[3]).unwrap();
    assert_eq!(data[..2], [1, 23]);
    let end = 16 + u16::from_le_bytes([data[14], data[15]]) as usize;
    let secret = key.decrypt(Pkcs1v15Encrypt, &data[16..end]).unwrap();
    let cipher = Aes256Gcm::new_from_slice(&secret).unwrap();
    let encrypted = [&data[end + 16..], &data[end..end + 16]].concat();
    let iv: &[u8; 12] = data[2..14].try_into().unwrap();
    let plaintext = cipher
        .decrypt(
            iv.into(),
            Payload {
                msg: &encrypted,
                aad: tokens[2].as_bytes(),
            },
        )
        .unwrap();
    assert_eq!(plaintext, b"fixture-password");
}

#[tokio::test]
async fn verifies_both_two_factor_forms_with_a_fresh_local_key() {
    let key = Arc::new(RsaPrivateKey::new(&mut OsRng, 2048).unwrap());
    let pem = STANDARD.encode(
        key.to_public_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap(),
    );
    for classic in [true, false] {
        let device = Device::new("galaxy-s23-android-14").unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let key = key.clone();
        let pem = pem.clone();
        let expected = device.device_id.to_string();
        let server=Server::new(Router::new().fallback(move |uri:Uri,h:HeaderMap,body:Bytes| {
            let key=key.clone();
            let pem=pem.clone();
            let id=expected.clone();
            observed.fetch_add(1,Ordering::Relaxed);
            async move {
                assert_eq!(h["x-ig-device-id"],id);
                let mut out=HeaderMap::new();
                let form=url::form_urlencoded::parse(&body).into_owned().collect::<HashMap<_,_>>();
                let params=||serde_json::from_str::<Value>(&form["params"]).unwrap();
                let issued=||json!({"payload":{"login_response":"{\"status\":\"ok\"}","headers":{"ig-set-authorization":"Bearer IGT:2:fixture","set-cookie":"nested=yes; Path=/"}}});
                let value=match uri.path(){
                    "/api/v1/launcher/mobileconfig/"=>{
                        out.insert("ig-set-password-encryption-key-id","23".parse().unwrap());
                        out.insert("ig-set-password-encryption-pub-key",pem.parse().unwrap());
                        out.insert("ig-set-x-mid","machine".parse().unwrap());
                        out.insert("x-ig-set-www-claim","fixture".parse().unwrap());
                        out.insert("set-cookie","login=yes; Path=/".parse().unwrap());
                        json!({"status":"ok"})
                    }
                    "/graphql_www"=>{
                        assert!(h.contains_key("x-meta-usdid"));
                        json!({"data":{"usdid_registration":{"success":true}}})
                    }
                    "/api/v1/attestation/create_android_keystore/"=>json!({"challenge_nonce":"nonce"}),
                    path if path.contains(PROCESS)=>json!({"layout":{"bloks_payload":{"data":[{"data":{"key":"CAA_ACCOUNT_ACCESS_CONTEXT:aac","initial":"context"}}]}}}),
                    path if path.contains(OAUTH)=>json!({"status":"ok"}),
                    path if path.contains(PASSWORD)=>{
                        let v=params();
                        assert_eq!(v["client_input_params"]["aac"],"context");
                        assert_envelope(&key,v["client_input_params"]["password"].as_str().unwrap());
                        if classic {json!({"status":"fail","two_factor_required":true,"two_factor_info":{"totp_two_factor_on":true,"two_factor_identifier":"id"}})}
                        else {json!({"two_step_verification_context":"test-context"})}
                    }
                    "/api/v1/accounts/two_factor_login/"=>{
                        let v:Value=serde_json::from_str(form["signed_body"].strip_prefix("SIGNATURE.").unwrap()).unwrap();
                        assert_eq!(v["two_factor_identifier"],"id");
                        assert_eq!(v["verification_code"].as_str().unwrap().len(),6);
                        issued()
                    }
                    path if path.contains("two_step_verification")=>{
                        let v=params();
                        assert_eq!(v["server_params"]["two_step_verification_context"],"test-context");
                        if path.contains("verify_code.async"){
                            assert_eq!(v["client_input_params"]["code"].as_str().unwrap().len(),6);
                            issued()
                        } else {json!({"status":"ok"})}
                    }
                    "/api/v1/accounts/current_user/"=>{
                        assert_eq!(h["authorization"],"Bearer IGT:2:fixture");
                        assert_eq!(h["x-mid"],"machine");
                        assert_eq!(h["x-ig-www-claim"],"fixture");
                        assert_eq!(h["cookie"],"login=yes; nested=yes");
                        assert!(!h.contains_key("x-meta-usdid"));
                        json!({"status":"ok","user":{"pk":123,"username":"test"}})
                    }
                    _=>panic!("unexpected step")
                };
                (out,axum::Json(value)).into_response()
            }
        })).await;
        let endpoints = Endpoints {
            api: server.url.clone(),
            bootstrap: server.url.clone(),
            probe: String::new(),
        };
        let credentials = Credentials {
            username: "test".into(),
            password: "fixture-password".into(),
            totp_secret: "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".into(),
            ..Default::default()
        };
        let client = private_client("", 4, Duration::from_secs(2)).unwrap();
        let result = authenticate(
            Private::fresh(&client),
            &endpoints,
            &credentials,
            Some(&device),
        )
        .await
        .unwrap();
        assert_eq!(result.user_id, "123");
        assert_eq!(count.load(Ordering::Relaxed), if classic { 8 } else { 11 });
    }
}

#[test]
fn only_verified_browser_sessions_retain_input_and_unhandled_challenges_stop() {
    let cookies = Some(json!([]));
    assert!(
        SessionOrigin::Password
            .retained_cookies(cookies.clone())
            .is_none()
    );
    assert!(
        SessionOrigin::BrowserCookies
            .retained_cookies(cookies)
            .is_some()
    );
    for info in [
        json!({}),
        json!({"totp_two_factor_on": false}),
        json!({"totp_two_factor_on": true, "two_factor_identifier": ""}),
    ] {
        let mut reply = Reply {
            status: 400,
            headers: HeaderMap::new(),
            value: json!({"two_factor_required": true, "two_factor_info": info}),
        };
        assert_eq!(
            Challenge::from_reply(&reply).err().unwrap().code,
            "unsupported_two_factor"
        );
        reply.status = 429;
        assert!(matches!(Challenge::from_reply(&reply), Ok(Challenge::None)));
    }
}
