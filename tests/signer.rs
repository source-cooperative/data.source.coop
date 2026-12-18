//! Native tests for the KMS wire format in `signer` (included via `#[path]`):
//! a JWT assembled from a KMS `Sign` response must verify against the
//! configured public key, as AWS STS and the Source API verify it via JWKS.
//! The KMS call itself goes through a Workers binding and is wasm-only.

#[allow(dead_code)] // `KmsKey::arn` is read only by the wasm half.
#[path = "../src/signer.rs"]
mod signer;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::{EncodePublicKey, LineEnding};
use rsa::signature::{SignatureEncoding, Signer, Verifier};
use rsa::RsaPrivateKey;
use sha2::Sha256;
use signer::*;

const ARN: &str = "arn:aws:kms:us-west-2:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab";

/// Answer a KMS `Sign` request as KMS would, with `private`.
fn kms_sign(private: &RsaPrivateKey, request: &str) -> String {
    let request: serde_json::Value = serde_json::from_str(request).unwrap();
    assert_eq!(request["KeyId"], ARN);
    assert_eq!(request["MessageType"], "RAW");
    assert_eq!(request["SigningAlgorithm"], "RSASSA_PKCS1_V1_5_SHA_256");
    let message = STANDARD
        .decode(request["Message"].as_str().unwrap())
        .unwrap();
    let signature = SigningKey::<Sha256>::new(private.clone()).sign(&message);
    serde_json::json!({ "KeyId": ARN, "Signature": STANDARD.encode(signature.to_bytes()) })
        .to_string()
}

#[test]
fn a_kms_signed_jwt_verifies_against_the_configured_public_key() {
    let private = RsaPrivateKey::new(&mut rand_core::OsRng, 2048).unwrap();
    let pem = private
        .to_public_key()
        .to_public_key_pem(LineEnding::LF)
        .unwrap();
    let key = KmsKey::new(ARN.into(), "data-proxy-2".into(), &pem, None).unwrap();
    assert_eq!(key.endpoint, "https://kms.us-west-2.amazonaws.com/");
    let stub = Some("http://localhost:9000/.kms".to_string());
    let alias = "arn:aws:kms:us-west-2:123456789012:alias/data-proxy-oidc-production";
    assert!(KmsKey::new(alias.into(), "k".into(), &pem, None).is_ok());
    let overridden = KmsKey::new(ARN.into(), "k".into(), &pem, stub.clone()).unwrap();
    assert_eq!(Some(overridden.endpoint), stub);

    let input = signing_input(
        &key.kid,
        "scv1:conn:abc",
        "https://data.source.coop",
        "sts.amazonaws.com",
        1_700_000_000,
        "j1",
    );
    let jwt = jwt_from_response(&input, &kms_sign(&private, &sign_request(ARN, &input))).unwrap();

    let (signed, signature) = jwt.rsplit_once('.').unwrap();
    assert_eq!(signed, input);
    let signature = Signature::try_from(&URL_SAFE_NO_PAD.decode(signature).unwrap()[..]).unwrap();
    VerifyingKey::<Sha256>::new(key.public_key.clone())
        .verify(signed.as_bytes(), &signature)
        .expect("the JWT verifies against the configured public key");

    let part = |i: usize| -> serde_json::Value {
        serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(jwt.split('.').nth(i).unwrap())
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        part(0),
        serde_json::json!({ "alg": "RS256", "typ": "JWT", "kid": "data-proxy-2" })
    );
    let claims = part(1);
    assert_eq!(claims["sub"], "scv1:conn:abc");
    assert_eq!(claims["aud"], "sts.amazonaws.com");
    assert_eq!(claims["exp"], 1_700_000_000 + TTL_SECS);
}

#[test]
fn a_kms_error_is_an_error_not_a_token() {
    let err = jwt_from_response(
        "h.p",
        r#"{"__type":"AccessDeniedException","message":"not authorized to perform kms:Sign"}"#,
    )
    .unwrap_err();
    assert!(err.contains("AccessDeniedException"), "{err}");
}

#[test]
fn only_a_kms_key_or_alias_arn_names_a_region() {
    let pem = RsaPrivateKey::new(&mut rand_core::OsRng, 2048)
        .unwrap()
        .to_public_key()
        .to_public_key_pem(LineEnding::LF)
        .unwrap();
    for arn in [
        "alias/proxy",
        "arn:aws:kms:us-west-2:123456789012:user/proxy",
        "arn:aws:kms::123456789012:key/x",
        "1234abcd",
    ] {
        assert!(
            KmsKey::new(arn.into(), "k".into(), &pem, None).is_err(),
            "{arn}"
        );
    }
}

#[test]
fn the_payload_hash_is_hex_sha256() {
    assert_eq!(
        payload_hash(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn the_public_key_parses_as_kms_prints_it_or_as_pem() {
    let public = RsaPrivateKey::new(&mut rand_core::OsRng, 2048)
        .unwrap()
        .to_public_key();
    let pem = public.to_public_key_pem(LineEnding::LF).unwrap();
    // `aws kms get-public-key --query PublicKey --output text`: one line.
    let bare = STANDARD.encode(public.to_public_key_der().unwrap().as_bytes());
    for (form, text) in [
        ("pem", pem.clone()),
        ("bare", bare.clone()),
        (
            "unwrapped pem",
            format!("-----BEGIN PUBLIC KEY-----\n{bare}\n-----END PUBLIC KEY-----\n"),
        ),
        ("escaped pem", pem.trim_end().replace('\n', "\\n")),
    ] {
        let key = KmsKey::new(ARN.into(), "k".into(), &text, None)
            .unwrap_or_else(|e| panic!("{form}: {e}"));
        assert_eq!(key.public_key, public, "{form}");
    }
    assert!(parse_public_key("not a key").is_err());
}
