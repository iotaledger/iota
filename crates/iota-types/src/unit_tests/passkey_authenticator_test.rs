// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;

use fastcrypto::{
    hash::HashFunction,
    rsa::{Base64UrlUnpadded, Encoding as _},
    secp256r1::Secp256r1PublicKey as FcSecp256r1PublicKey,
    traits::ToFromBytes,
};
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, ObjectId, SignatureScheme, Transaction, UserSignature,
    crypto::{
        Intent, IntentMessage, MultisigAggregatedSignature, MultisigCommittee, MultisigMember,
        MultisigMemberSignature, PasskeyAuthenticator, SimpleSignature,
    },
};
use p256::pkcs8::DecodePublicKey;
use passkey_authenticator::{Authenticator, UserCheck, UserValidationMethod};
use passkey_client::Client;
use passkey_types::{
    Bytes, Passkey,
    ctap2::{Aaguid, Ctap2Error},
    rand::random_vec,
    webauthn::{
        AttestationConveyancePreference, CredentialCreationOptions, CredentialRequestOptions,
        PublicKeyCredentialCreationOptions, PublicKeyCredentialParameters,
        PublicKeyCredentialRequestOptions, PublicKeyCredentialRpEntity, PublicKeyCredentialType,
        PublicKeyCredentialUserEntity, UserVerificationRequirement,
    },
};
use url::Url;

use crate::{
    base_types::dbg_addr,
    crypto::{DefaultHash, PublicKey},
    error::IotaError,
    object::Object,
    signature::{AuthenticatorTrait, VerifyParams},
    transaction::{TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI},
};

/// Helper struct to initialize passkey client.
pub struct MyUserValidationMethod {}

#[async_trait::async_trait]
impl UserValidationMethod for MyUserValidationMethod {
    type PasskeyItem = Passkey;

    fn is_verification_enabled(&self) -> Option<bool> {
        Some(true)
    }

    fn is_presence_enabled(&self) -> bool {
        true
    }

    async fn check_user<'a>(
        &self,
        _credential: Option<&'a Self::PasskeyItem>,
        _presence: bool,
        _verification: bool,
    ) -> Result<UserCheck, Ctap2Error> {
        Ok(UserCheck {
            presence: true,
            verification: true,
        })
    }
}

/// Response with fields from passkey authentication.
#[derive(Debug)]
pub struct PasskeyResponse<T> {
    user_sig_bytes: Vec<u8>,
    authenticator_data: Vec<u8>,
    client_data_json: String,
    intent_msg: IntentMessage<T>,
    sender: Address,
}

/// The signature checks the newest protocol version applies.
fn latest_verify_params() -> VerifyParams {
    VerifyParams::from_protocol_config(&ProtocolConfig::get_for_max_version_UNSAFE())
}

/// Create a new passkey credential, derives its address
/// and request a signature from passkey for a test transaction.
async fn create_credential_and_sign_test_tx(
    origin: &Url,
    request: CredentialCreationOptions,
) -> PasskeyResponse<Transaction> {
    create_credential_and_sign_test_tx_with_encoding(origin, request, false)
        .await
        .unwrap()
}

/// This function works like [create_credential_and_sign_test_tx]. If `compact`
/// is set, the public key is in the SEC1 compact encoding `0x05 || x`. Returns
/// `None` if that encoding decodes to the negated key, which happens for about
/// half of all keys.
async fn create_credential_and_sign_test_tx_with_encoding(
    origin: &Url,
    request: CredentialCreationOptions,
    compact: bool,
) -> Option<PasskeyResponse<Transaction>> {
    // Set up authenticator and client.
    let my_aaguid = Aaguid::new_empty();
    let user_validation_method = MyUserValidationMethod {};
    let store: Option<Passkey> = None;
    let my_authenticator = Authenticator::new(my_aaguid, store, user_validation_method);
    let mut my_client = Client::new(my_authenticator);

    // Create credential with the request option.
    let my_webauthn_credential = my_client.register(origin, request, None).await.unwrap();
    let verifying_key = p256::ecdsa::VerifyingKey::from_public_key_der(
        my_webauthn_credential
            .response
            .public_key
            .unwrap()
            .as_slice(),
    )
    .unwrap();

    // Derive its compact pubkey from DER format.
    let encoded_point = verifying_key.to_encoded_point(false);
    let x = encoded_point.x();
    let y = encoded_point.y();
    let prefix = if y.unwrap()[31] % 2 == 0 { 0x02 } else { 0x03 };
    let mut pk_bytes = vec![prefix];
    pk_bytes.extend_from_slice(x.unwrap());
    if compact {
        let canonical = FcSecp256r1PublicKey::from_bytes(&pk_bytes).unwrap();
        pk_bytes[0] = 0x05;
        if FcSecp256r1PublicKey::from_bytes(&pk_bytes).unwrap() != canonical {
            return None;
        }
    }
    let pk = PublicKey::try_from_bytes(SignatureScheme::PasskeyAuthenticator, &pk_bytes).unwrap();

    // Derives its iota address and make a test transaction with it as sender.
    let sender = Address::from(&pk);
    let recipient = dbg_addr(2);
    let object_id = ObjectId::ZERO;
    let object = Object::immutable_with_id_for_testing(object_id);
    let gas_price = 1000;
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        None,
        object.object_ref(),
        gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        gas_price,
    );
    let intent_msg = IntentMessage::new(Intent::iota_transaction(), tx);

    // Compute the challenge as blake2b_hash(intent_msg(tx)). This is the challenge
    // for the passkey to sign.
    let passkey_digest = intent_msg.signing_digest();

    // Send the challenge to the passkey to sign with the rp_id.
    let credential_request = CredentialRequestOptions {
        public_key: PublicKeyCredentialRequestOptions {
            challenge: Bytes::from(passkey_digest.to_vec()),
            timeout: None,
            rp_id: Some(String::from(origin.domain().unwrap())),
            allow_credentials: None,
            user_verification: UserVerificationRequirement::default(),
            attestation: Default::default(),
            attestation_formats: None,
            extensions: None,
            hints: None,
        },
    };

    let authenticated_cred = my_client
        .authenticate(origin, credential_request, None)
        .await
        .unwrap();

    // Parse the response, gets the signature from der format and normalize it to
    // lower s.
    let sig_bytes_der = authenticated_cred.response.signature.as_slice();
    let sig = p256::ecdsa::Signature::from_der(sig_bytes_der).unwrap();
    let sig_bytes = sig.normalize_s().unwrap_or(sig).to_bytes();

    // Parse authenticator_data and client_data_json from response.
    let authenticator_data = authenticated_cred.response.authenticator_data.as_slice();
    let client_data_json = authenticated_cred.response.client_data_json.as_slice();

    // Prepare flag || sig || pk.
    let mut user_sig_bytes = vec![SignatureScheme::Secp256r1.to_u8()];
    user_sig_bytes.extend_from_slice(&sig_bytes);
    user_sig_bytes.extend_from_slice(&pk_bytes);

    Some(PasskeyResponse {
        user_sig_bytes,
        authenticator_data: authenticator_data.to_vec(),
        client_data_json: String::from_utf8_lossy(client_data_json).to_string(),
        intent_msg,
        sender,
    })
}

fn make_credential_creation_option(origin: &Url) -> CredentialCreationOptions {
    let challenge_bytes_from_rp: Bytes = random_vec(32).into();
    let user_entity = PublicKeyCredentialUserEntity {
        id: random_vec(32).into(),
        display_name: "Johnny Passkey".into(),
        name: "jpasskey@example.org".into(),
    };
    CredentialCreationOptions {
        public_key: PublicKeyCredentialCreationOptions {
            rp: PublicKeyCredentialRpEntity {
                id: None, // Leaving the ID as None means use the effective domain
                name: origin.domain().unwrap().into(),
            },
            user: user_entity,
            challenge: challenge_bytes_from_rp,
            pub_key_cred_params: vec![PublicKeyCredentialParameters {
                ty: PublicKeyCredentialType::PublicKey,
                alg: coset::iana::Algorithm::ES256,
            }],
            timeout: None,
            exclude_credentials: None,
            authenticator_selection: None,
            hints: None,
            attestation: AttestationConveyancePreference::None,
            attestation_formats: None,
            extensions: None,
        },
    }
}

#[tokio::test]
async fn test_passkey_serde() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let passkey = PasskeyAuthenticator::new(
        response.authenticator_data,
        response.client_data_json,
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    )
    .unwrap();
    let serialized = bcs::to_bytes(&passkey).unwrap();

    // deser back to passkey authenticator is the same
    let deserialized: PasskeyAuthenticator = bcs::from_bytes(&serialized).unwrap();
    assert_eq!(passkey, deserialized);

    // serde round trip for user signature is the same
    let signature = UserSignature::PasskeyAuthenticator(passkey);
    let serialized_str = serde_json::to_string(&signature).unwrap();
    let deserialized: UserSignature = serde_json::from_str(&serialized_str).unwrap();
    assert_eq!(deserialized.to_bytes(), signature.to_bytes());
}

#[tokio::test]
async fn test_passkey_authenticator() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let sig = UserSignature::PasskeyAuthenticator(
        PasskeyAuthenticator::new(
            response.authenticator_data,
            response.client_data_json,
            SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap(),
    );

    let res = sig.verify_claims(
        &response.intent_msg,
        response.sender,
        &latest_verify_params(),
    );
    assert!(res.is_ok());
}

#[tokio::test]
async fn test_passkey_fails_invalid_json() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let client_data_json_missing_type = r#"{"challenge":"9-fH7nX8Nb1JvUynz77mv1kXOkGkg1msZb2qhvZssGI","origin":"http://localhost:5173","crossOrigin":false}"#;
    let err = PasskeyAuthenticator::new(
        response.authenticator_data.clone(),
        client_data_json_missing_type.to_string(),
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("missing field"));

    const CORRECT_LEN: usize = DefaultHash::OUTPUT_SIZE;
    let client_data_json_too_short = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN - 1])
    );
    let res = PasskeyAuthenticator::new(
        response.authenticator_data.clone(),
        client_data_json_too_short,
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    );
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("invalid challenge length")
    );

    let client_data_json_too_long = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN + 1])
    );
    let res_2 = PasskeyAuthenticator::new(
        response.authenticator_data.clone(),
        client_data_json_too_long,
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    );
    assert!(
        res_2
            .unwrap_err()
            .to_string()
            .contains("invalid challenge length")
    );

    let client_data_json_correct = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN])
    );
    let res_3 = PasskeyAuthenticator::new(
        response.authenticator_data,
        client_data_json_correct,
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    );
    assert!(res_3.is_ok());
}

#[tokio::test]
async fn test_passkey_fails_invalid_challenge() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let fake_client_data_json = r#"{"type":"webauthn.get","challenge":"wrong_base64_encoding","origin":"http://localhost:5173","crossOrigin":false}"#;
    let passkey = PasskeyAuthenticator::new(
        response.authenticator_data,
        fake_client_data_json.to_string(),
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    );
    let err = passkey.unwrap_err();
    assert!(
        err.to_string()
            .contains("unable to decode base64urlunpadded challenge")
    );
}

#[tokio::test]
async fn test_passkey_fails_wrong_client_data_type() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let fake_client_data_json = r#"{"type":"webauthn.create","challenge":"9-fH7nX8Nb1JvUynz77mv1kXOkGkg1msZb2qhvZssGI","origin":"http://localhost:5173","crossOrigin":false}"#;
    let passkey = PasskeyAuthenticator::new(
        response.authenticator_data,
        fake_client_data_json.to_string(),
        SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
    );
    let err = passkey.unwrap_err();
    assert!(err.to_string().contains("unknown variant"));
}

#[tokio::test]
async fn test_real_passkey_output() {
    // response from a real passkey authenticator created in iCloud, from typescript client: https://passkey-example.vercel.app/ (repo: https://github.com/MystenLabs/passkey-example)
    let address =
        Address::from_str("0x9c0c00e929f08431583dad0e9409b5afb20cdbae0043fa5577f2577dbe88a0db")
            .unwrap();
    let sig = UserSignature::from_base64("BiUL6eJ3+l0jTWmL4buH5lE8Vxe1+ge6xSU0oczBPpmt+h0AAAAAkwF7InR5cGUiOiJ3ZWJhdXRobi5nZXQiLCJjaGFsbGVuZ2UiOiJ5TzEtb3VBczFBRUsyOWd0X1dJTGM4ZndDdlFjMkhEQmEwX2dTU3RpU1FzIiwib3JpZ2luIjoiaHR0cHM6Ly9wYXNza2V5LWV4YW1wbGUudmVyY2VsLmFwcCIsImNyb3NzT3JpZ2luIjpmYWxzZX1iAu0JsgVDVgBZQJhsl9MUZmUfUkNTh1qCg0zNWFrXfTx3NKuakm8Wqaa3qnfo+s9K2KvfYp8jT8BazhK7bi9YSmsCATpOyeWH387SdhY7+172wODmilJnXx5QcaUnR+3QlEM=").unwrap();
    let tx = Transaction::from_base64("AAAAAJwMAOkp8IQxWD2tDpQJta+yDNuuAEP6VXfyV32+iKDbARrKzR59iiRcEIbBEBlB283cnWUBeUeKCiMa3UKM6NURNRHQFAAAAAAgVLos3IwH9g4OHDSWiKyUZCvixybPtnDQIeML1f+ErGOcDADpKfCEMVg9rQ6UCbWvsgzbrgBD+lV38ld9voig2+gDAAAAAAAAgIQeAAAAAAAA").unwrap();
    let res = sig.verify_claims(&tx.intent_message(), address, &latest_verify_params());
    assert!(res.is_ok());
}

/// A well-formed challenge (correct length) that does not match the
/// transaction's signing digest constructs successfully but is rejected at
/// verification.
#[tokio::test]
async fn test_passkey_wrong_challenge_fails_verification() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let wrong_challenge_json = format!(
        r#"{{"type":"webauthn.get","challenge":"{}","origin":"http://localhost:5173","crossOrigin":false}}"#,
        Base64UrlUnpadded::encode_string(&[0u8; DefaultHash::OUTPUT_SIZE])
    );
    let sig = UserSignature::PasskeyAuthenticator(
        PasskeyAuthenticator::new(
            response.authenticator_data,
            wrong_challenge_json,
            SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap(),
    );
    let res = sig.verify_claims(
        &response.intent_msg,
        response.sender,
        &latest_verify_params(),
    );
    let err = res.unwrap_err();
    assert!(
        err.to_string()
            .contains("passkey challenge does not match expected message")
    );
}

#[tokio::test]
async fn test_passkey_compact_public_key_gated_by_protocol_config() {
    let origin = Url::parse("https://www.iota.org").unwrap();
    let lenient = VerifyParams::new(true, true, true);
    let strict = lenient.clone().with_secp256r1_strict_public_keys(true);

    // A passkey whose public key is in the compact encoding, standalone and in
    // a multisig. Each attempt succeeds with probability 1/2.
    let mut compact = None;
    for _ in 0..64 {
        let request = make_credential_creation_option(&origin);
        compact = create_credential_and_sign_test_tx_with_encoding(&origin, request, true).await;
        if compact.is_some() {
            break;
        }
    }
    let compact = compact.expect("no key with a valid compact encoding found");
    // A passkey whose public key is in the compressed encoding.
    let request = make_credential_creation_option(&origin);
    let canonical = create_credential_and_sign_test_tx(&origin, request).await;

    let to_passkey = |response: &PasskeyResponse<Transaction>| {
        PasskeyAuthenticator::new(
            response.authenticator_data.clone(),
            response.client_data_json.clone(),
            SimpleSignature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap()
    };
    let compact_passkey = to_passkey(&compact);
    let canonical_passkey = to_passkey(&canonical);

    let multisig_pk = MultisigCommittee::new(
        vec![MultisigMember::new(compact_passkey.public_key(), 1)],
        1,
    )
    .unwrap();
    let multisig = MultisigAggregatedSignature::new_unchecked(
        vec![MultisigMemberSignature::Passkey(compact_passkey.clone())],
        0b1,
        multisig_pk.clone(),
    );

    let verify = |params: &VerifyParams| {
        (
            canonical_passkey
                .verify_claims(&canonical.intent_msg, canonical.sender, params)
                .is_ok(),
            compact_passkey
                .verify_claims(&compact.intent_msg, compact.sender, params)
                .is_ok(),
            multisig
                .verify_claims(&compact.intent_msg, (&multisig_pk).into(), params)
                .is_ok(),
        )
    };
    assert_eq!(verify(&lenient), (true, true, true));
    assert_eq!(verify(&strict), (true, false, false));

    let err = compact_passkey
        .verify_claims(&compact.intent_msg, compact.sender, &strict)
        .unwrap_err();
    assert!(
        matches!(err, IotaError::InvalidSignature { error } if error.contains("compact encoding"))
    );
}
