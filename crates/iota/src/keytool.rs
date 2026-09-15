// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[cfg(test)]
#[path = "unit_tests/keytool_tests.rs"]
mod keytool_tests;

use std::{
    fmt::{Debug, Display, Formatter},
    path::PathBuf,
};

use anyhow::{anyhow, bail};
use aws_config::BehaviorVersion;
use aws_sdk_kms::{
    Client as KmsClient,
    primitives::Blob,
    types::{MessageType, SigningAlgorithmSpec},
};
use bip32::DerivationPath;
use clap::*;
use fastcrypto::{
    encoding::{Base64, Encoding, Hex},
    hash::HashFunction,
    secp256k1::recoverable::Secp256k1Sig,
};
use iota_keys::{
    key_derive::generate_new_key,
    keypair_file::{
        read_authority_keypair_from_file, read_keypair_from_file, write_authority_keypair_to_file,
        write_keypair_to_file,
    },
    keystore::{AccountKeystore, Keystore, StoredKey},
};
use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk_crypto::{
    Signer as _, ToFromBase64, ToFromBech32, ToFromBytes as _, ed25519::Ed25519PrivateKey,
    simple::SimpleKeypair,
};
use iota_sdk_types::{
    Address, SenderSignedTransaction, SignatureScheme, Transaction,
    crypto::{
        Intent, IntentMessage, MultisigAggregatedSignature, MultisigCommittee, MultisigMember,
        PasskeyAuthenticator, PublicKey as SdkPublicKey, SimpleSignature, ThresholdUnit,
        UserSignature, WeightUnit,
    },
};
use iota_types::{
    crypto::{DefaultHash, EncodeDecodeBase64, PublicKey, get_authority_key_pair},
    error::IotaResult,
    move_authenticator::MoveAuthenticatorExt,
    signature::{AuthenticatorTrait, VerifyParams},
    transaction::TransactionAPI,
};
use json_to_table::{Orientation, json_to_table};
use serde::Serialize;
use serde_json::json;
use tabled::{
    builder::Builder,
    settings::{Modify, Rotate, Width, object::Rows},
};
use tracing::info;

use crate::{
    PrintableResult,
    key_identity::{
        KeyIdentity, get_identity_address_from_keystore, get_identity_alias_from_keystore,
    },
    signing::{ExternalKeySource, SignData, connect_ledger, ledger_path, sign_secure},
};

#[derive(Subcommand)]
pub enum KeyToolCommand {
    /// Convert private key in Hex or Base64 to new format (Bech32
    /// encoded 33 byte flag || private key starting with "iotaprivkey").
    /// Hex private key format import and export are both deprecated in
    /// IOTA Wallet and IOTA CLI Keystore. Use `iota keytool import` if you
    /// wish to import a key to IOTA Keystore.
    Convert { value: String },
    /// Given a Base64 encoded transaction bytes, decode its components. If a
    /// signature is provided, verify the signature against the transaction
    /// and output the result.
    DecodeOrVerifyTx {
        #[arg(long)]
        tx_bytes: String,
        #[arg(long)]
        sig: Option<UserSignature>,
        /// The network whose signature rules to verify against, at the newest
        /// protocol version this CLI supports. Use `unknown` for devnet and
        /// local networks.
        #[arg(long, value_enum, default_value_t = Chain::Unknown)]
        network: Chain,
    },
    /// Given a Base64 encoded MultiSig signature, decode its components.
    /// If tx_bytes is passed in, verify the multisig.
    DecodeMultiSig {
        #[arg(long)]
        multisig: MultisigAggregatedSignature,
        #[arg(long)]
        tx_bytes: Option<String>,
        /// The network whose signature rules to verify against, at the newest
        /// protocol version this CLI supports. Use `unknown` for devnet and
        /// local networks.
        #[arg(long, value_enum, default_value_t = Chain::Unknown)]
        network: Chain,
    },
    /// Decode a Base64 encoded signature and print its deserialized content.
    /// Also supports decoding a Base64 encoded SenderSignedTransaction and
    /// extracts the signature from there.
    DecodeSig { sig: String },
    /// Output the private key of the given key identity in IOTA CLI Keystore as
    /// Bech32 encoded string starting with `iotaprivkey`.
    Export {
        /// An IOTA address or its alias.
        key_identity: KeyIdentity,
    },
    /// Generate a new keypair with key scheme flag {ed25519 | secp256k1 |
    /// secp256r1} with optional derivation path, default to
    /// m/44'/4218'/0'/0'/0' for ed25519 or m/54'/4218'/0'/0/0 for secp256k1
    /// or m/74'/4218'/0'/0/0 for secp256r1. Word length can be { word12 |
    /// word15 | word18 | word21 | word24} default to word12
    /// if not specified.
    ///
    /// The keypair file is output to the current directory. The content of the
    /// file is a Bech32 encoded string of 33-byte `flag || privkey` or for an
    /// authority a Base64 encoded string of 33-byte formatted as `flag ||
    /// privkey`.
    ///
    /// Use `iota client new-address` if you want to generate and save the key
    /// into iota.keystore.
    Generate {
        key_scheme: SignatureScheme,
        derivation_path: Option<DerivationPath>,
        word_length: Option<String>,
    },
    /// Add a new key to IOTA CLI Keystore using either the input mnemonic
    /// phrase, a Bech32 encoded 33-byte `flag || privkey` starting with
    /// "iotaprivkey" or a seed, the key scheme flag {ed25519 | secp256k1 |
    /// secp256r1} and an optional derivation path, default to
    /// m/44'/4218'/0'/0'/0' for ed25519 or m/54'/4218'/0'/0/0 for secp256k1
    /// or m/74'/4218'/0'/0/0 for secp256r1. Supports mnemonic phrase of
    /// word length 12, 15, 18, 21, 24. Set an alias for the key with the
    /// --alias flag. If no alias is provided, the tool will automatically
    /// generate one.
    Import {
        /// Sets an alias for this address. The alias must start with a letter
        /// and can contain only letters, digits, dots, hyphens (-), or
        /// underscores (_).
        #[arg(long)]
        alias: Option<String>,
        input_string: String,
        key_scheme: SignatureScheme,
        derivation_path: Option<DerivationPath>,
    },
    /// Import a key from Ledger hardware wallet.
    ImportLedger {
        /// Sets an alias for this address. The alias must start with a letter
        /// and can contain only letters, digits, dots, hyphens (-), or
        /// underscores (_).
        #[arg(long)]
        alias: Option<String>,
        #[arg(default_value = "m/44'/4218'/0'/0'/0'")]
        derivation_path: DerivationPath,
    },
    /// List all keys by its IOTA address, Base64 encoded public key, key scheme
    /// name in iota.keystore.
    List {
        /// Sort by alias
        #[arg(long, short = 's')]
        sort_by_alias: bool,
    },
    /// To MultiSig IOTA Address. Pass in a list of all public keys `flag || pk`
    /// in Base64. See `keytool list` for example public keys.
    MultiSigAddress {
        #[arg(long)]
        threshold: ThresholdUnit,
        #[arg(long, num_args(1..))]
        pks: Vec<SdkPublicKey>,
        #[arg(long, num_args(1..))]
        weights: Vec<WeightUnit>,
    },
    /// Provides a list of participating signatures (`flag || sig || pk` encoded
    /// in Base64), threshold, a list of all public keys and a list of their
    /// weights that define the MultiSig address. Returns a valid MultiSig
    /// signature and its sender address. The result can be used as
    /// signature field for `iota client execute-signed-tx`. The sum
    /// of weights of all signatures must be >= the threshold.
    ///
    /// The order of `sigs` must be the same as the order of `pks`.
    /// e.g. for [pk1, pk2, pk3, pk4, pk5], [sig1, sig2, sig5] is valid, but
    /// [sig2, sig1, sig5] is invalid.
    MultiSigCombinePartialSig {
        #[arg(long, num_args(1..))]
        sigs: Vec<UserSignature>,
        #[arg(long, num_args(1..))]
        pks: Vec<SdkPublicKey>,
        #[arg(long, num_args(1..))]
        weights: Vec<WeightUnit>,
        #[arg(long)]
        threshold: ThresholdUnit,
    },
    /// Read the content at the provided file path. The accepted format can be
    /// [enum SimpleKeypair] (Base64 encoded of 33-byte `flag || privkey`) or
    /// `type AuthorityKeyPair` (Base64 encoded `privkey`). It prints its
    /// Base64 encoded public key and the key scheme flag.
    Show { file: PathBuf },
    /// Create signature using the private key for the given address (or its
    /// alias) in iota keystore. Any signature commits to a [struct
    /// IntentMessage] consisting of the Base64 encoded of the BCS serialized
    /// transaction bytes itself and its intent. If intent is absent, default
    /// will be used.
    Sign {
        #[arg(long)]
        address: KeyIdentity,
        #[arg(long)]
        data: String,
        #[arg(long)]
        intent: Option<Intent>,
    },
    /// Create signature using the private key for the given address (or its
    /// alias) in iota keystore for arbitrary data. The data is treated as hex
    /// bytes to sign directly and not wrapped in an intent.
    SignRaw {
        #[arg(long)]
        address: KeyIdentity,
        #[arg(long)]
        data: String,
    },
    /// Creates a signature by leveraging AWS KMS. Pass in a key-id to leverage
    /// Amazon KMS to sign a message and the base64 pubkey.
    /// Generate PubKey from pem using iotaledger/base64pemkey
    /// Any signature commits to a [struct IntentMessage] consisting of the
    /// Base64 encoded of the BCS serialized transaction bytes itself and
    /// its intent. If intent is absent, default will be used.
    SignKMS {
        #[arg(long)]
        data: String,
        #[arg(long)]
        keyid: String,
        #[arg(long)]
        intent: Option<Intent>,
        #[arg(long)]
        base64pk: String,
    },
    /// Compute the digest of a transaction from its Base64 encoded bytes.
    TxDigest { tx_bytes: String },
    /// Update an old alias to a new one.
    /// If a new alias is not provided, a random one will be generated.
    UpdateAlias {
        /// An IOTA address or its alias.
        key_identity: KeyIdentity,
        /// The alias must start with a letter and can contain only letters,
        /// digits, dots, hyphens (-), or underscores (_).
        new_alias: Option<String>,
    },
}

// Command Output types
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AliasUpdate {
    old_alias: String,
    new_alias: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedMultiSig {
    public_base64_key: String,
    sig_base64: String,
    weight: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedMultiSigOutput {
    multisig_address: Address,
    participating_keys_signatures: Vec<DecodedMultiSig>,
    pub_keys: Vec<MultiSigOutput>,
    threshold: usize,
    sig_verify_result: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum DecodedSigOutput {
    Signature {
        scheme: String,
        public_key_base64: String,
        address: String,
        signature_hex: String,
    },
    MultiSig {
        multisig_address: String,
        threshold: usize,
        participating_signatures: Vec<DecodedMultiSig>,
    },
    Passkey(Box<PasskeyAuthenticator>),
    MoveAuthenticator {
        call_arguments: Vec<String>,
        type_arguments: serde_json::Value,
        object_to_authenticate: serde_json::Value,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodeOrVerifyTxOutput {
    tx: Transaction,
    result: Option<IotaResult>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Key {
    #[serde(skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    pub(crate) iota_address: Address,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_base64_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) public_base64_key_with_flag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flag: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mnemonic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    derivation_path: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedKey {
    exported_private_key: String,
    key: Key,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigAddress {
    multisig_address: String,
    multisig: Vec<MultiSigOutput>,
    threshold: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigCombinePartialSig {
    multisig_address: Address,
    multisig_parsed: MultisigAggregatedSignature,
    multisig_serialized: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigOutput {
    address: Address,
    public_base64_key_with_flag: String,
    weight: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertOutput {
    bech32_with_flag: String, // latest IOTA Keystore and IOTA Wallet import/export format
    base64_with_flag: String, // IOTA Keystore storage format
    scheme: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializedSig {
    serialized_sig_base64: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignRawData {
    iota_address: Address,
    // Hex encoded raw data that was signed.
    raw_data: String,
    // Base64 encoded public key.
    public_key: String,
    // Hex encoded public key.
    public_key_hex: String,
    // Hex encoded raw signature (without flag and pubkey).
    signature_hex: String,
    // Base64 encoded `flag || signature || pubkey` for a complete
    // serialized IOTA signature.
    iota_signature: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxDigestOutput {
    // Base58
    digest: String,
    digest_hex: String,
    signing_digest_hex: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum CommandOutput {
    Convert(ConvertOutput),
    DecodeMultiSig(DecodedMultiSigOutput),
    DecodeOrVerifyTx(DecodeOrVerifyTxOutput),
    DecodeSig(DecodedSigOutput),
    Error(String),
    Export(ExportedKey),
    Generate(Key),
    Import(Key),
    List(Vec<Key>),
    MultiSigAddress(MultiSigAddress),
    MultiSigCombinePartialSig(MultiSigCombinePartialSig),
    Show(Key),
    Sign(SignData),
    SignRaw(SignRawData),
    SignKMS(SerializedSig),
    TxDigest(TxDigestOutput),
    UpdateAlias(AliasUpdate),
}

impl KeyToolCommand {
    pub async fn execute(self, keystore: &mut Keystore) -> Result<CommandOutput, anyhow::Error> {
        let cmd_result = Ok(match self {
            KeyToolCommand::Convert { value } => {
                let result = convert_private_key_to_bech32(value)?;
                CommandOutput::Convert(result)
            }
            KeyToolCommand::DecodeMultiSig {
                multisig,
                tx_bytes,
                network,
            } => {
                let members = multisig.committee().members();
                let signatures = multisig.signatures();
                let indices = multisig.indices()?;
                let address = Address::from(multisig.committee());

                let pub_keys = members
                    .iter()
                    .map(|member| MultiSigOutput {
                        address: member.public_key().into(),
                        public_base64_key_with_flag: member.public_key().to_base64(),
                        weight: member.weight(),
                    })
                    .collect::<Vec<MultiSigOutput>>();

                let threshold = multisig.committee().threshold() as usize;

                let mut output = DecodedMultiSigOutput {
                    multisig_address: address,
                    participating_keys_signatures: vec![],
                    pub_keys,
                    threshold,
                    sig_verify_result: "".to_string(),
                };

                for (signature, i) in signatures.iter().zip(indices) {
                    let member = members
                        .get(i as usize)
                        .ok_or_else(|| anyhow!("Invalid public keys index"))?;
                    output.participating_keys_signatures.push(DecodedMultiSig {
                        public_base64_key: member.public_key().to_base64(),
                        sig_base64: Base64::encode(signature.as_ref()),
                        weight: member.weight().to_string(),
                    })
                }

                if let Some(tx_bytes) = tx_bytes {
                    let tx = Transaction::from_base64(&tx_bytes)
                        .map_err(|e| anyhow!("Invalid tx bytes: {e}"))?;
                    let s = UserSignature::Multisig(multisig);
                    let res = s.verify_claims(
                        &tx.intent_message(),
                        address,
                        &latest_verify_params(network),
                    );

                    match res {
                        Ok(()) => output.sig_verify_result = "OK".to_string(),
                        Err(e) => output.sig_verify_result = e.to_string(),
                    };
                };

                CommandOutput::DecodeMultiSig(output)
            }
            KeyToolCommand::DecodeSig { sig } => {
                // Try to decode as UserSignature first, then fallback to
                // SenderSignedTransaction (which contains a SenderSignedTransaction)
                let signature = match UserSignature::from_base64(&sig) {
                    Ok(sig) => sig,
                    Err(_) => {
                        // Try decoding as SenderSignedTransaction
                        let tx = SenderSignedTransaction::from_base64(&sig).map_err(|e| {
                            anyhow!("Failed to decode as signature or transaction: {e}")
                        })?;
                        tx.into_signed_transaction()
                            .signatures
                            .into_iter()
                            .next()
                            .ok_or_else(|| anyhow!("Transaction has no signatures"))?
                    }
                };
                let decoded = match signature {
                    UserSignature::Simple(s) => {
                        let pk = PublicKey::try_from_bytes(s.scheme(), s.to_public_key().as_ref())
                            .map_err(|e| anyhow!("Invalid public key bytes: {e}"))?;
                        let address = Address::from(&pk);
                        let public_key_base64 = pk.encode_base64();
                        let signature_hex = format!("0x{}", Hex::encode(s.signature_bytes()));
                        DecodedSigOutput::Signature {
                            scheme: lowercase_key_scheme(s.scheme()),
                            public_key_base64,
                            address: address.to_string(),
                            signature_hex,
                        }
                    }
                    UserSignature::Multisig(multisig) => {
                        let members = multisig.committee().members();
                        let signatures = multisig.signatures();
                        let indices = multisig.indices()?;
                        let address = Address::from(multisig.committee());

                        let mut participating_signatures = vec![];

                        for (signature, i) in signatures.iter().zip(indices) {
                            let member = members
                                .get(i as usize)
                                .ok_or_else(|| anyhow!("Invalid public keys index"))?;
                            participating_signatures.push(DecodedMultiSig {
                                public_base64_key: member.public_key().to_base64(),
                                sig_base64: Base64::encode(signature.as_ref()),
                                weight: member.weight().to_string(),
                            })
                        }

                        DecodedSigOutput::MultiSig {
                            multisig_address: address.to_string(),
                            threshold: multisig.committee().threshold() as usize,
                            participating_signatures,
                        }
                    }
                    UserSignature::PasskeyAuthenticator(passkey) => {
                        DecodedSigOutput::Passkey(Box::new(passkey))
                    }
                    UserSignature::MoveAuthenticator(move_auth) => {
                        let call_arguments: Vec<String> = move_auth
                            .call_args()
                            .iter()
                            .map(|arg| {
                                serde_json::to_string(&arg).unwrap_or_else(|_| format!("{arg:?}"))
                            })
                            .collect();
                        let type_arguments = serde_json::to_value(move_auth.type_args())
                            .map_err(|e| anyhow!("Failed to serialize type_arguments: {e}"))?;
                        let object_to_authenticate = serde_json::to_value(
                            move_auth.object_to_authenticate(),
                        )
                        .map_err(|e| anyhow!("Failed to serialize object_to_authenticate: {e}"))?;
                        DecodedSigOutput::MoveAuthenticator {
                            call_arguments,
                            type_arguments,
                            object_to_authenticate,
                        }
                    }
                    _ => unimplemented!(
                        "a new UserSignature variant was added and needs to be handled"
                    ),
                };
                CommandOutput::DecodeSig(decoded)
            }
            KeyToolCommand::DecodeOrVerifyTx {
                tx_bytes,
                sig,
                network,
            } => {
                let tx = Transaction::from_base64(&tx_bytes)
                    .map_err(|e| anyhow!("Invalid tx bytes: {e:?}"))?;
                match sig {
                    None => {
                        CommandOutput::DecodeOrVerifyTx(DecodeOrVerifyTxOutput { tx, result: None })
                    }
                    Some(s) => {
                        let res = s.verify_claims(
                            &tx.intent_message(),
                            tx.sender(),
                            &latest_verify_params(network),
                        );
                        CommandOutput::DecodeOrVerifyTx(DecodeOrVerifyTxOutput {
                            tx,
                            result: Some(res),
                        })
                    }
                }
            }
            KeyToolCommand::Export { key_identity } => {
                let address = get_identity_address_from_keystore(key_identity, keystore)?;
                let stored = keystore.get_key(&address)?;

                match stored {
                    StoredKey::KeyPair(keypair) => {
                        let mut key = Key::from(stored);
                        key.alias = keystore.get_alias_by_address(&address).ok();

                        let key = ExportedKey {
                            exported_private_key: keypair
                                .to_bech32()
                                .map_err(|_| anyhow!("Cannot decode keypair"))?,
                            key,
                        };

                        CommandOutput::Export(key)
                    }
                    StoredKey::Account(_) => {
                        bail!("Cannot export: account addresses are not backed by private keys");
                    }
                    StoredKey::External { source, .. } => {
                        bail!("Cannot export external keys from {source}");
                    }
                }
            }
            KeyToolCommand::Generate {
                key_scheme,
                derivation_path,
                word_length,
            } => match key_scheme {
                SignatureScheme::Bls12381 => {
                    let (iota_address, kp) = get_authority_key_pair();
                    let file_name = format!("bls-{iota_address}.key");
                    write_authority_keypair_to_file(&kp, file_name)?;
                    let public_base64_key_with_flag = encode_public_key_with_flag_base64(
                        SignatureScheme::Bls12381.to_u8(),
                        kp.public_key().bytes(),
                    );
                    CommandOutput::Generate(Key {
                        alias: None,
                        iota_address,
                        source: "keypair".to_string(),
                        public_base64_key: Some(Base64::encode(kp.public_key().bytes())),
                        public_base64_key_with_flag: Some(public_base64_key_with_flag),
                        key_scheme: Some(lowercase_key_scheme(key_scheme)),
                        flag: Some(SignatureScheme::Bls12381.to_u8()),
                        mnemonic: None,
                        peer_id: None,
                        derivation_path: None,
                    })
                }
                _ => {
                    let (iota_address, ikp, _scheme, phrase) =
                        generate_new_key(key_scheme, derivation_path, word_length)?;
                    let file = format!("{iota_address}.key");
                    write_keypair_to_file(&ikp, file)?;
                    let mut key = Key::from(ikp);
                    key.mnemonic = Some(phrase);
                    CommandOutput::Generate(key)
                }
            },
            KeyToolCommand::Import {
                alias,
                input_string,
                key_scheme,
                derivation_path,
            } => match SimpleKeypair::from_bech32(&input_string) {
                Ok(ikp) => {
                    info!("Importing Bech32 encoded private key to keystore");
                    let stored = ikp.into();
                    let mut key = Key::from(&stored);

                    keystore.add_key(alias, stored)?;
                    key.alias = Some(keystore.get_alias_by_address(&key.iota_address)?);

                    CommandOutput::Import(key)
                }
                Err(_) => {
                    let iota_address = match Hex::decode(&input_string.replace("0x", "")) {
                        Ok(seed) => {
                            info!("Importing seed to keystore");
                            if seed.len() != 64 {
                                bail!(
                                    "Invalid seed length: {}, only 64 byte seeds are supported",
                                    seed.len()
                                );
                            }
                            keystore.import_from_seed(&seed, key_scheme, derivation_path, alias)?
                        }
                        Err(_) => {
                            info!("Importing mnemonic to keystore");
                            keystore.import_from_mnemonic(
                                &input_string,
                                key_scheme,
                                derivation_path,
                                alias,
                            )?
                        }
                    };

                    let ikp = keystore.get_key(&iota_address)?;
                    let mut key = Key::from(ikp);

                    key.alias = Some(keystore.get_alias_by_address(&key.iota_address)?);

                    CommandOutput::Import(key)
                }
            },
            KeyToolCommand::ImportLedger {
                alias,
                derivation_path,
            } => {
                info!("Importing Ledger to keystore");
                let ledger = connect_ledger()?;
                ledger.open_app().await?;
                let public_key = ledger
                    .get_public_key(&ledger_path(&derivation_path)?)
                    .await?;
                keystore.import_from_external(
                    ExternalKeySource::Ledger.as_str(),
                    PublicKey::try_from_bytes(SignatureScheme::Ed25519, public_key.bytes())
                        .map_err(|e| anyhow!(e))?,
                    Some(derivation_path),
                    alias,
                )?;
                let ikp = keystore.get_key(&public_key.derive_address())?;
                let mut key = Key::from(ikp);

                key.alias = Some(keystore.get_alias_by_address(&key.iota_address)?);

                CommandOutput::Import(key)
            }
            KeyToolCommand::List { sort_by_alias } => {
                let mut keys = keystore
                    .keys()
                    .into_iter()
                    .map(|pk| {
                        let mut key = Key::from(pk);
                        key.alias = keystore.get_alias_by_address(&key.iota_address).ok();
                        key
                    })
                    .collect::<Vec<Key>>();
                if sort_by_alias {
                    keys.sort_unstable();
                }
                CommandOutput::List(keys)
            }
            KeyToolCommand::MultiSigAddress {
                threshold,
                pks,
                weights,
            } => {
                let multisig_pk = multisig_public_key(pks, weights, threshold)?;
                let address: Address = (&multisig_pk).into();
                let multisig_output = multisig_pk
                    .members()
                    .iter()
                    .map(|member| MultiSigOutput {
                        address: Address::from(member.public_key()),
                        public_base64_key_with_flag: member.public_key().to_base64(),
                        weight: member.weight(),
                    })
                    .collect();
                let output = MultiSigAddress {
                    multisig_address: address.to_string(),
                    multisig: multisig_output,
                    threshold,
                };

                CommandOutput::MultiSigAddress(output)
            }
            KeyToolCommand::MultiSigCombinePartialSig {
                sigs,
                pks,
                weights,
                threshold,
            } => {
                let multisig_pk = multisig_public_key(pks, weights, threshold)?;
                let address: Address = (&multisig_pk).into();
                let multisig = MultisigAggregatedSignature::new(sigs, multisig_pk)?;
                let multisig_serialized = Base64::encode(multisig.to_bytes());
                CommandOutput::MultiSigCombinePartialSig(MultiSigCombinePartialSig {
                    multisig_address: address,
                    multisig_parsed: multisig,
                    multisig_serialized,
                })
            }
            KeyToolCommand::Show { file } => {
                let res = read_keypair_from_file(&file);
                match res {
                    Ok(ikp) => {
                        let key = Key::from(ikp);
                        CommandOutput::Show(key)
                    }
                    Err(_) => match read_authority_keypair_from_file(&file) {
                        Ok(keypair) => {
                            let public_base64_key = Base64::encode(keypair.public_key().bytes());
                            let public_base64_key_with_flag = encode_public_key_with_flag_base64(
                                SignatureScheme::Bls12381.to_u8(),
                                keypair.public_key().bytes(),
                            );
                            CommandOutput::Show(Key {
                                alias: None, // alias does not get stored in key files
                                iota_address: authority_key_address(keypair.public_key().bytes()),
                                source: "keypair".to_string(),
                                public_base64_key: Some(public_base64_key),
                                public_base64_key_with_flag: Some(public_base64_key_with_flag),
                                key_scheme: Some(lowercase_key_scheme(SignatureScheme::Bls12381)),
                                flag: Some(SignatureScheme::Bls12381.to_u8()),
                                peer_id: None,
                                mnemonic: None,
                                derivation_path: None,
                            })
                        }
                        Err(e) => CommandOutput::Error(format!(
                            "Failed to read keypair at path {file:?}, err: {e}"
                        )),
                    },
                }
            }
            KeyToolCommand::Sign {
                address,
                data,
                intent,
            } => {
                let address = get_identity_address_from_keystore(address, keystore)?;
                let intent = intent.unwrap_or_else(Intent::iota_transaction);
                let msg = Transaction::from_base64(&data)
                    .map_err(|e| anyhow!("Cannot deserialize data as Transaction {e:?}"))?;
                let intent_msg = IntentMessage::new(intent, msg);
                let raw_intent_msg: String = Base64::encode(bcs::to_bytes(&intent_msg)?);
                let mut hasher = DefaultHash::default();
                hasher.update(bcs::to_bytes(&intent_msg)?);
                let digest = hasher.finalize().digest;

                let signature =
                    sign_secure(keystore, &address, &intent_msg.value, intent_msg.intent).await?;

                CommandOutput::Sign(SignData {
                    iota_address: address,
                    raw_tx_data: data,
                    intent,
                    raw_intent_msg,
                    digest: Base64::encode(digest),
                    iota_signature: signature.to_base64(),
                })
            }
            KeyToolCommand::SignRaw { address, data } => {
                let address = get_identity_address_from_keystore(address, keystore)?;
                let bytes = Hex::decode(&data).map_err(|e| anyhow!("Invalid hex data: {e:?}"))?;
                let stored = keystore.get_key(&address)?;
                let ikp = match stored {
                    StoredKey::KeyPair(kp) => kp,
                    _ => bail!("Not a keypair"),
                };
                let signature: SimpleSignature = ikp.sign(&bytes);
                let iota_signature = signature.to_base64();
                let public_key = PublicKey::from(ikp).encode_base64();
                let public_key_hex = Hex::encode_with_format(PublicKey::from(ikp).as_ref());
                let signature_hex = Hex::encode_with_format(signature.signature_bytes());

                CommandOutput::SignRaw(SignRawData {
                    iota_address: address,
                    raw_data: data,
                    public_key,
                    public_key_hex,
                    signature_hex,
                    iota_signature,
                })
            }
            KeyToolCommand::SignKMS {
                data,
                keyid,
                intent,
                base64pk,
            } => {
                // Currently only supports secp256k1 keys
                let pk_owner = PublicKey::decode_base64(&base64pk)
                    .map_err(|e| anyhow!("Invalid base64 key: {e:?}"))?;
                let address_owner = Address::from(&pk_owner);
                info!("Address For Corresponding KMS Key: {}", address_owner);
                info!("Raw tx_bytes to execute: {}", data);
                let intent = intent.unwrap_or_else(Intent::iota_transaction);
                info!("Intent: {:?}", intent);
                let msg = Transaction::from_base64(&data)
                    .map_err(|e| anyhow!("Cannot deserialize data as Transaction {e:?}"))?;
                let intent_msg = IntentMessage::new(intent, msg);
                info!(
                    "Raw intent message: {:?}",
                    Base64::encode(bcs::to_bytes(&intent_msg)?)
                );
                let mut hasher = DefaultHash::default();
                hasher.update(bcs::to_bytes(&intent_msg)?);
                let digest = hasher.finalize().digest;
                info!("Digest to sign: {:?}", Base64::encode(digest));

                // Set up the KMS client in default region.
                let http_client = aws_smithy_http_client::Builder::new()
                    .tls_provider(aws_smithy_http_client::tls::Provider::Rustls(
                        aws_smithy_http_client::tls::rustls_provider::CryptoMode::Ring,
                    ))
                    .build_https();
                let config = aws_config::defaults(BehaviorVersion::latest())
                    .http_client(http_client)
                    .load()
                    .await;
                let kms = KmsClient::new(&config);

                // Sign the message, normalize the signature and then compacts it
                // serialize_compact is loaded as bytes for Secp256k1Signature
                let response = kms
                    .sign()
                    .key_id(keyid)
                    .message_type(MessageType::Raw)
                    .message(Blob::new(digest))
                    .signing_algorithm(SigningAlgorithmSpec::EcdsaSha256)
                    .send()
                    .await?;
                let sig_bytes_der = response
                    .signature
                    .expect("Requires Asymmetric Key Generated in KMS");

                let mut external_sig = Secp256k1Sig::from_der(sig_bytes_der.as_ref())?;
                external_sig.normalize_s();
                let sig_compact = external_sig.serialize_compact();

                let mut serialized_sig = vec![SignatureScheme::Secp256k1.to_u8()];
                serialized_sig.extend_from_slice(&sig_compact);
                serialized_sig.extend_from_slice(pk_owner.as_ref());
                let serialized_sig = Base64::encode(&serialized_sig);
                CommandOutput::SignKMS(SerializedSig {
                    serialized_sig_base64: serialized_sig,
                })
            }
            KeyToolCommand::TxDigest { tx_bytes } => {
                let tx = match Transaction::from_base64(&tx_bytes) {
                    Ok(tx) => tx,
                    Err(_) => {
                        SenderSignedTransaction::from_base64(&tx_bytes)?
                            .into_signed_transaction()
                            .transaction
                    }
                };
                CommandOutput::TxDigest(TxDigestOutput {
                    digest: tx.digest().to_string(),
                    digest_hex: format!("0x{}", Hex::encode(tx.digest())),
                    signing_digest_hex: format!("0x{}", Hex::encode(tx.signing_digest())),
                })
            }
            KeyToolCommand::UpdateAlias {
                key_identity,
                new_alias,
            } => {
                let old_alias = get_identity_alias_from_keystore(key_identity, keystore)?;
                let new_alias = keystore.update_alias(&old_alias, new_alias.as_deref())?;
                CommandOutput::UpdateAlias(AliasUpdate {
                    old_alias,
                    new_alias,
                })
            }
        });

        cmd_result
    }
}

impl From<SimpleKeypair> for Key {
    fn from(ikp: SimpleKeypair) -> Self {
        Key::from(&StoredKey::from(ikp))
    }
}

impl From<&StoredKey> for Key {
    fn from(stored: &StoredKey) -> Self {
        if matches!(stored, StoredKey::Account { .. }) {
            Self {
                alias: None, // this is retrieved later
                iota_address: stored.address(),
                source: stored.source().to_string(),
                public_base64_key: None,
                public_base64_key_with_flag: None,
                key_scheme: None,
                mnemonic: None,
                flag: None,
                peer_id: None,
                derivation_path: None,
            }
        } else {
            let pk = stored.public();

            Self {
                alias: None, // this is retrieved later
                iota_address: stored.address(),
                source: stored.source().to_string(),
                public_base64_key: Some(Base64::encode(pk.as_ref())),
                public_base64_key_with_flag: Some(pk.encode_base64()),
                key_scheme: Some(lowercase_key_scheme(pk.scheme())),
                mnemonic: None,
                flag: Some(pk.flag()),
                peer_id: anemo_styling(&pk),
                derivation_path: stored.derivation_path().map(|d| d.to_string()),
            }
        }
    }
}

impl Display for CommandOutput {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            // Sign needs to be manually built because we need to wrap the very long
            // rawTxData string and rawIntentMsg strings into multiple rows due to
            // their lengths, which we cannot do with a JsonTable
            CommandOutput::Sign(data) => {
                let intent_table = json_to_table(&json!(&data.intent))
                    .with(tabled::settings::Style::rounded().horizontals([]))
                    .to_string();

                let mut builder = Builder::default();
                builder
                    .set_header([
                        "iotaSignature",
                        "digest",
                        "rawIntentMsg",
                        "intent",
                        "rawTxData",
                        "iotaAddress",
                    ])
                    .push_record([
                        &data.iota_signature,
                        &data.digest,
                        &data.raw_intent_msg,
                        &intent_table,
                        &data.raw_tx_data,
                        &data.iota_address.to_string(),
                    ]);
                let mut table = builder.build();
                table.with(Rotate::Left);
                table.with(tabled::settings::Style::rounded().horizontals([]));
                table.with(Modify::new(Rows::new(0..)).with(Width::wrap(160).keep_words()));
                write!(formatter, "{table}")
            }
            CommandOutput::MultiSigCombinePartialSig(data) => {
                // Build inner table for multisigParsed
                let parsed_table = json_to_table(&json!(&data.multisig_parsed))
                    .with(tabled::settings::Style::rounded().horizontals([]))
                    .to_string();

                let mut builder = Builder::default();
                builder
                    .set_header(["multisigSerialized", "multisigParsed", "multisigAddress"])
                    .push_record([
                        &data.multisig_serialized,
                        &parsed_table,
                        &data.multisig_address.to_string(),
                    ]);
                let mut table = builder.build();
                table.with(Rotate::Left);
                table.with(tabled::settings::Style::rounded().horizontals([]));
                table.with(Modify::new(Rows::new(0..)).with(Width::wrap(126).keep_words()));
                write!(formatter, "{table}")
            }
            CommandOutput::DecodeSig(decoded_sig) => {
                let mut builder = Builder::default();
                match decoded_sig {
                    DecodedSigOutput::Signature {
                        scheme,
                        public_key_base64,
                        address,
                        signature_hex,
                    } => {
                        builder
                            .set_header(["field", "value"])
                            .push_record(["type", "Signature"])
                            .push_record(["scheme", scheme.as_str()])
                            .push_record(["publicKey", public_key_base64.as_str()])
                            .push_record(["address", address.as_str()])
                            .push_record(["signature", signature_hex.as_str()]);
                    }
                    DecodedSigOutput::MultiSig {
                        multisig_address,
                        threshold,
                        participating_signatures,
                    } => {
                        builder
                            .set_header(["field", "value"])
                            .push_record(["type", "MultiSig"])
                            .push_record(["address", multisig_address.as_str()])
                            .push_record(["threshold", &threshold.to_string()])
                            .push_record([
                                "participating_signatures",
                                &serde_json::to_string(&participating_signatures).unwrap(),
                            ]);
                    }
                    DecodedSigOutput::Passkey(p) => {
                        let address = Address::from(p.public_key()).to_string();
                        let client_data_json = p.client_data_json();
                        let authenticator_data_hex =
                            format!("0x{}", Hex::encode(p.authenticator_data()));
                        builder
                            .set_header(["field", "value"])
                            .push_record(["type", "Passkey"])
                            .push_record(["address", &address])
                            .push_record(["clientDataJson", client_data_json])
                            .push_record(["authenticatorData", &authenticator_data_hex]);
                    }
                    DecodedSigOutput::MoveAuthenticator {
                        call_arguments,
                        type_arguments,
                        object_to_authenticate,
                    } => {
                        let call_args_str = serde_json::to_string(&call_arguments).unwrap();
                        let type_args_str = serde_json::to_string(&type_arguments).unwrap();
                        let obj_str =
                            serde_json::to_string_pretty(&object_to_authenticate).unwrap();
                        builder
                            .set_header(["field", "value"])
                            .push_record(["type", "MoveAuthenticator"])
                            .push_record(["callArguments", &call_args_str])
                            .push_record(["typeArguments", type_args_str.as_str()])
                            .push_record(["objectToAuthenticate", obj_str.as_str()]);
                    }
                }
                let mut table = builder.build();
                table.with(tabled::settings::Style::rounded().horizontals([]));
                table.with(Modify::new(Rows::new(0..)).with(Width::wrap(126).keep_words()));
                write!(formatter, "{table}")
            }
            CommandOutput::UpdateAlias(update) => {
                write!(
                    formatter,
                    "Old alias {} was updated to {}",
                    update.old_alias, update.new_alias
                )
            }
            _ => {
                let json_obj = json![self];
                let mut table = json_to_table(&json_obj);
                let style = tabled::settings::Style::rounded().horizontals([]);
                table.with(style);
                table.array_orientation(Orientation::Column);
                write!(formatter, "{table}")
            }
        }
    }
}

// when --json flag is used, any output result is transformed into a JSON pretty
// string and sent to std output
impl Debug for CommandOutput {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_string_pretty(self) {
            Ok(json) => write!(f, "{json}"),
            Err(err) => write!(f, "Error serializing JSON: {err}"),
        }
    }
}

impl PrintableResult for CommandOutput {}

/// The signature checks `chain` applies at the newest protocol version this
/// CLI supports.
fn latest_verify_params(chain: Chain) -> VerifyParams {
    VerifyParams::from_protocol_config(&ProtocolConfig::get_for_version(
        ProtocolVersion::MAX,
        chain,
    ))
}

/// Build and validate a [`MultisigCommittee`] from a list of public keys and
/// their corresponding weights. The number of keys must match the number of
/// weights.
fn multisig_public_key(
    pks: Vec<SdkPublicKey>,
    weights: Vec<WeightUnit>,
    threshold: ThresholdUnit,
) -> Result<MultisigCommittee, anyhow::Error> {
    if pks.len() != weights.len() {
        bail!(
            "Number of public keys ({}) does not match number of weights ({})",
            pks.len(),
            weights.len()
        );
    }
    let members = pks
        .into_iter()
        .zip(weights)
        .map(|(pk, w)| MultisigMember::new(pk, w))
        .collect();
    Ok(MultisigCommittee::new(members, threshold)?)
}

/// Converts legacy formatted private key to 33 bytes bech32 encoded private key
/// or vice versa. It can handle:
/// 1) Hex encoded 32 byte private key (assumes scheme is Ed25519), this is the legacy wallet format
/// 2) Base64 encoded 32 bytes private key (assumes scheme is Ed25519)
/// 3) Base64 encoded 33 bytes private key with flag.
/// 4) Bech32 encoded 33 bytes private key with flag.
fn convert_private_key_to_bech32(value: String) -> Result<ConvertOutput, anyhow::Error> {
    let ikp = match SimpleKeypair::from_bech32(&value) {
        Ok(s) => s,
        Err(_) => match Hex::decode(&value) {
            Ok(decoded) => {
                if decoded.len() != 32 {
                    bail!(
                        "Invalid private key length, expected 32 but got {}",
                        decoded.len()
                    );
                }
                SimpleKeypair::from(Ed25519PrivateKey::from_bytes(&decoded)?)
            }
            Err(_) => match Base64::decode(&value)
                .ok()
                .and_then(|bytes| SimpleKeypair::from_bytes(&bytes).ok())
            {
                Some(ikp) => ikp,
                None => match Ed25519PrivateKey::from_base64(&value) {
                    Ok(kp) => SimpleKeypair::from(kp),
                    Err(_) => bail!("Invalid private key encoding"),
                },
            },
        },
    };

    Ok(ConvertOutput {
        bech32_with_flag: ikp
            .to_bech32()
            .map_err(|_| anyhow!("Cannot encode keypair"))?,
        base64_with_flag: Base64::encode(ikp.to_bytes()),
        scheme: lowercase_key_scheme(ikp.scheme()),
    })
}

fn anemo_styling(pk: &PublicKey) -> Option<String> {
    if let PublicKey::Ed25519(public_key) = pk {
        Some(anemo::PeerId(public_key.0).to_string())
    } else {
        None
    }
}

/// The lowercase spelling of a key scheme, as used in CLI output and accepted
/// as an `iota keytool` argument.
///
/// `SignatureScheme`'s `Display` renders the variant name; the CLI has always
/// emitted the lowercase form, and scripts parse it.
pub(crate) fn lowercase_key_scheme(scheme: SignatureScheme) -> String {
    scheme.to_string().to_lowercase()
}

/// Authority keys have no on-chain account; this address only labels key
/// files and `keytool` output.
fn authority_key_address(public_key: &[u8]) -> Address {
    let mut hasher = DefaultHash::default();
    hasher.update([SignatureScheme::Bls12381.to_u8()]);
    hasher.update(public_key);
    Address::new(hasher.finalize().digest)
}

fn encode_public_key_with_flag_base64(flag: u8, public_key: &[u8]) -> String {
    let mut bytes: Vec<u8> = Vec::new();
    bytes.extend_from_slice(&[flag]);
    bytes.extend_from_slice(public_key);
    Base64::encode(&bytes[..])
}
