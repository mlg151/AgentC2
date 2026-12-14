use agentc2_core::companion_access::{AccessError, AccessState};
use http::{HeaderMap, HeaderValue, header};
use serde_json::{Value, from_slice, to_vec};

fn fixture() -> Value {
    from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap()
}

#[test]
fn accepts_deployed_https_cookie_only_for_the_expected_origin_and_lifetime() {
    let fixture = fixture();
    let access = AccessState::parse(&to_vec(&fixture["saved"]).unwrap()).unwrap();
    assert_eq!(access.port(), 43127);
    assert_eq!(access.cookie_name(), "__Host-agenthq");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::HOST,
        HeaderValue::from_static("fixture.qa.ts.net:8443"),
    );
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_str(fixture["saved"]["url"].as_str().unwrap()).unwrap(),
    );
    headers.append(header::COOKIE, HeaderValue::from_static("another=1"));
    let cookie = HeaderValue::from_str(fixture["cookie"].as_str().unwrap()).unwrap();
    headers.append(header::COOKIE, cookie.clone());
    let now = fixture["now"].as_u64().unwrap();
    let device = access.authorize(&headers, true, now).unwrap();
    assert_eq!(
        device.id,
        fixture["saved"]["devices"][0]["id"].as_str().unwrap()
    );
    assert_eq!(device.name, "Fixture phone");
    assert_eq!(
        access.authorize(&headers, true, device.expires_at).err(),
        Some(AccessError::NotPaired)
    );

    for (name, value) in [
        (header::HOST, "fixture.qa.ts.net"),
        (header::ORIGIN, "https://other.ts.net"),
        (header::ORIGIN, "null"),
        (
            header::HeaderName::from_static("tailscale-funnel-request"),
            "",
        ),
    ] {
        let mut bad = headers.clone();
        bad.insert(name, HeaderValue::from_static(value));
        assert_eq!(
            access.authorize(&bad, false, now).err(),
            Some(AccessError::InvalidOrigin)
        );
    }
    let mut duplicate = headers.clone();
    duplicate.append(header::ORIGIN, headers[header::ORIGIN].clone());
    assert_eq!(
        access.check_origin(&duplicate, true),
        Err(AccessError::InvalidOrigin)
    );
    headers.remove(header::ORIGIN);
    assert_eq!(
        access.check_origin(&headers, true),
        Err(AccessError::InvalidOrigin)
    );
    assert!(access.authorize(&headers, false, now).is_ok());
    headers.append(header::COOKIE, cookie);
    assert_eq!(
        access.authorize(&headers, false, now).err(),
        Some(AccessError::NotPaired)
    );
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("__Host-agenthq=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    );
    assert_eq!(
        access.authorize(&headers, false, now).err(),
        Some(AccessError::NotPaired)
    );
}

#[test]
fn exports_a_v1_invitation_without_storing_the_bearer_or_clobbering() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    let root = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let saved = fixture()["saved"].clone();
    let access = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let before = now();
    let link = access.issue_invitation(root.path()).unwrap();
    assert!(link.expires_at >= before + 900_000 && link.expires_at <= now() + 900_000);
    let token = link
        .url
        .strip_prefix("https://fixture.qa.ts.net:8443/companion.html#pair=")
        .unwrap();
    assert_eq!(token.len(), 43);
    assert_eq!(URL_SAFE_NO_PAD.decode(token).unwrap().len(), 32);
    let path = root.path().join("companion-invitation.json");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        from_slice::<Value>(&bytes).unwrap(),
        serde_json::json!({
            "origin": saved["url"], "expiresAt": link.expires_at,
            "secretHash": format!("{:x}", Sha256::digest(token.as_bytes())),
        })
    );
    assert_eq!(
        access.issue_invitation(root.path()).err().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            access.issue_invitation(root.path()).err().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}

#[test]
fn validates_saved_shape_and_defaults_legacy_transport_to_https() {
    let mut saved = fixture()["saved"].clone();
    saved.as_object_mut().unwrap().remove("transport");
    assert_eq!(
        AccessState::parse(&to_vec(&saved).unwrap())
            .unwrap()
            .cookie_name(),
        "__Host-agenthq"
    );
    let mut low_port = saved.clone();
    low_port["port"] = 1023.into();
    assert_eq!(
        AccessState::parse(&to_vec(&low_port).unwrap()).err(),
        Some(AccessError::InvalidConfig)
    );
    saved["requests"] = serde_json::json!({});
    assert_eq!(
        AccessState::parse(&to_vec(&saved).unwrap()).err(),
        Some(AccessError::InvalidConfig)
    );
}

#[test]
fn restricts_legacy_private_http_to_the_tailnet_range_and_distinct_cookie() {
    let fixture = fixture();
    let mut saved = fixture["saved"].clone();
    saved["transport"] = "tailnet-http".into();
    for bad in [
        "http://100.63.255.255:8080",
        "http://100.128.0.1:8080",
        "https://100.64.0.10:8080",
        "http://host.ts.net",
        "http://100.64.0.10/path",
        "http://user@100.64.0.10",
        "http://100.64.0.10/?x",
        "http://100.64.0.10/#x",
    ] {
        saved["url"] = bad.into();
        assert_eq!(
            AccessState::parse(&to_vec(&saved).unwrap()).err(),
            Some(AccessError::InvalidConfig)
        );
    }
    saved["url"] = "http://100.127.255.254:8080".into();
    let access = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    assert_eq!(access.cookie_name(), "agenthq-tailnet");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::HOST,
        HeaderValue::from_static("100.127.255.254:8080"),
    );
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://100.127.255.254:8080"),
    );
    let cookie = fixture["cookie"].as_str().unwrap();
    headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
    let now = fixture["now"].as_u64().unwrap();
    assert_eq!(
        access.authorize(&headers, true, now).err(),
        Some(AccessError::NotPaired)
    );
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&cookie.replacen("__Host-agenthq", "agenthq-tailnet", 1)).unwrap(),
    );
    assert!(access.authorize(&headers, true, now).is_ok());
    saved["enabled"] = false.into();
    let disabled = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    assert_eq!(
        disabled.check_origin(&headers, false),
        Err(AccessError::InvalidOrigin)
    );
}
