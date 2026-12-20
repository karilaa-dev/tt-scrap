//! Extraction JSON captured from tt-scrap 2.3.2 with synthetic metadata.
//! Validate the dynamic IDs and shared expiry before comparing all other fields.
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tt_scrap::{
    Config,
    model::{Assets, Extraction, Route},
    platform::normalize,
};
use uuid::Uuid;

#[derive(Deserialize)]
struct Fixture {
    name: String,
    input: Value,
    expected: Value,
}

fn check_fields(
    value: &mut Value,
    assets: &Assets,
    expiry: &Value,
    post_id: Uuid,
    ids: &mut HashSet<Uuid>,
) {
    match value {
        Value::Object(v) => {
            if let Some(id) = v.get_mut("asset_id") {
                let token = id.as_str().unwrap();
                let source = assets.get(token).unwrap();
                let asset_id = Uuid::parse_str(token).unwrap();
                assert!(ids.insert(asset_id));
                assert_eq!(source.asset.asset_id, asset_id);
                assert_eq!(source.extraction_id, post_id);
                assert_eq!(source.asset.download_url, format!("/v1/assets/{token}"));
                *id = json!("<asset>");
                assert_eq!(v["download_url"], source.asset.download_url);
                v.insert("download_url".into(), json!("/v1/assets/<asset>"));
            }
            if let Some(time) = v.get_mut("expires_at") {
                assert_eq!(time, expiry);
                *time = json!("<expiry>");
            }
            for child in v.values_mut() {
                check_fields(child, assets, expiry, post_id, ids);
            }
        }
        Value::Array(v) => {
            for child in v {
                check_fields(child, assets, expiry, post_id, ids);
            }
        }
        _ => {}
    }
}

#[test]
fn public_extractions_match_the_reference_contract() {
    let cfg = Config::parse(&HashMap::from([
        ("TT_SCRAP_API_KEY".into(), "fixture-key-only".into()),
        ("DB_URL".into(), "postgresql://localhost/unused".into()),
    ]))
    .unwrap();
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("fixtures/extractions.json")).unwrap();
    let assets = Assets::new(&cfg);
    for Fixture {
        name,
        input,
        expected,
    } in fixtures
    {
        let id = expected["source_id"].as_str().unwrap();
        let post = match expected["method"].as_str() {
            Some("app") => normalize::instagram(
                &assets.batch(Route::Instagram("fixture".into())),
                id,
                &input,
                0,
            ),
            Some("legacy") => normalize::legacy(&assets.batch(Route::Legacy), id, &input),
            None => normalize::tiktok(
                &assets.batch(Route::TikTok {
                    identity: "private".into(),
                    user_agent: "private".into(),
                    referer: "private".into(),
                }),
                id,
                &input,
                0,
            ),
            _ => panic!("unexpected fixture provider"),
        }
        .unwrap();
        let expiry = json!(post.expires_at);
        let post_id = post.extraction_id;
        let mut actual = json!(Extraction {
            source_url: expected["source_url"].as_str().unwrap().into(),
            resolved_url: expected["resolved_url"].as_str().unwrap().into(),
            post: Arc::new(post)
        });
        assert_eq!(actual["extraction_id"], post_id.to_string());
        actual["extraction_id"] = json!("<extraction>");
        check_fields(&mut actual, &assets, &expiry, post_id, &mut HashSet::new());
        assert_eq!(actual, expected, "{name}");
    }
}
