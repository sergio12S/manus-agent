use bip39::Mnemonic;
use serde::{Deserialize, Serialize};
use solana_sdk::{
    derivation_path::DerivationPath,
    signature::{Keypair, SeedDerivable, Signer},
};
use std::str::FromStr;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use solana_sdk::pubkey::Pubkey;

const WALLET_SECRET_VERSION: u8 = 1;
const AUTO_DISCOVERY_ACCOUNTS: u32 = 20;
/// DER header of an Ed25519 private key in PKCS#8; the seed follows.
const PKCS8_ED25519: &[u8] = &[
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Zeroize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WalletDerivation {
    LegacySeed32,
    Bip44 {
        path: String,
    },
    /// A bare Ed25519 key without a recovery phrase, kept in `seed`.
    ImportedKey,
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct StoredWalletSecret {
    pub version: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mnemonic: String,
    /// 32-byte Ed25519 seed in hex, only for `ImportedKey`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    pub derivation: WalletDerivation,
}

impl StoredWalletSecret {
    pub fn legacy(mnemonic: &Mnemonic) -> Self {
        Self {
            version: WALLET_SECRET_VERSION,
            mnemonic: mnemonic.to_string(),
            seed: None,
            derivation: WalletDerivation::LegacySeed32,
        }
    }

    /// Read a key file: a Solana CLI keypair (`[1,2,…]`, 64 numbers) or an unencrypted PKCS#8
    /// PEM with an Ed25519 key, such as the `worker.pem` of the marketplace guide.
    pub fn from_key_file(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let seed: Zeroizing<Vec<u8>> = if text.starts_with('[') {
            let bytes: Zeroizing<Vec<u8>> = Zeroizing::new(
                serde_json::from_str(text)
                    .map_err(|_| anyhow::anyhow!("the key file is not a list of 64 bytes"))?,
            );
            // Also checks that the public half belongs to the secret half.
            let keypair = Keypair::try_from(bytes.as_slice())
                .map_err(|_| anyhow::anyhow!("the key file is not a valid Solana keypair"))?;
            let derived = Keypair::from_seed(&bytes[..32])
                .map_err(|_| anyhow::anyhow!("the key file is not a valid Solana keypair"))?;
            anyhow::ensure!(
                derived.pubkey() == keypair.pubkey(),
                "the two halves of the keypair do not match"
            );
            Zeroizing::new(bytes[..32].to_vec())
        } else if let Some(body) = text
            .strip_prefix("-----BEGIN PRIVATE KEY-----")
            .and_then(|rest| rest.trim_end().strip_suffix("-----END PRIVATE KEY-----"))
        {
            use base64::Engine as _;
            let body: Zeroizing<String> =
                Zeroizing::new(body.chars().filter(|c| !c.is_whitespace()).collect());
            let der = Zeroizing::new(
                base64::engine::general_purpose::STANDARD
                    .decode(body.as_bytes())
                    .map_err(|_| anyhow::anyhow!("the PEM file is damaged"))?,
            );
            // RFC 8410: version 0, Ed25519, and a 32-byte seed. Nothing else is accepted.
            match der.strip_prefix(PKCS8_ED25519) {
                Some(seed) if seed.len() == 32 => Zeroizing::new(seed.to_vec()),
                _ => anyhow::bail!("the PEM file does not hold an unencrypted Ed25519 key"),
            }
        } else {
            anyhow::bail!(
                "unknown key file; use a Solana CLI keypair (JSON) or an Ed25519 PKCS#8 PEM"
            );
        };
        Ok(Self {
            version: WALLET_SECRET_VERSION,
            mnemonic: String::new(),
            seed: Some(hex::encode(seed.as_slice())),
            derivation: WalletDerivation::ImportedKey,
        })
    }

    pub fn decode(plaintext: &str) -> anyhow::Result<Self> {
        if plaintext.trim_start().starts_with('{') {
            let stored: Self = serde_json::from_str(plaintext)
                .map_err(|error| anyhow::anyhow!("Invalid wallet secret envelope: {}", error))?;
            if stored.version != WALLET_SECRET_VERSION {
                return Err(anyhow::anyhow!(
                    "Unsupported wallet secret version {}",
                    stored.version
                ));
            }
            if stored.derivation == WalletDerivation::ImportedKey {
                stored.derive_keypair()?;
            } else {
                Mnemonic::from_str(stored.mnemonic.trim())
                    .map_err(|error| anyhow::anyhow!("Invalid stored mnemonic: {}", error))?;
            }
            return Ok(stored);
        }

        let mnemonic = Mnemonic::from_str(plaintext.trim())
            .map_err(|error| anyhow::anyhow!("Invalid legacy mnemonic: {}", error))?;
        Ok(Self::legacy(&mnemonic))
    }

    pub fn encode(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn derive_keypair(&self) -> anyhow::Result<Keypair> {
        if self.derivation == WalletDerivation::ImportedKey {
            let seed = self
                .seed
                .as_deref()
                .and_then(|text| hex::decode(text).ok())
                .map(Zeroizing::new)
                .filter(|seed| seed.len() == 32)
                .ok_or_else(|| anyhow::anyhow!("Invalid stored key"))?;
            return Keypair::from_seed(&seed)
                .map_err(|error| anyhow::anyhow!("Invalid stored key: {}", error));
        }
        let mnemonic = Mnemonic::from_str(self.mnemonic.trim())
            .map_err(|error| anyhow::anyhow!("Invalid stored mnemonic: {}", error))?;
        let seed = mnemonic.to_seed("");
        match &self.derivation {
            WalletDerivation::LegacySeed32 => Keypair::from_seed(&seed[..32])
                .map_err(|error| anyhow::anyhow!("Legacy keypair derivation failed: {}", error)),
            WalletDerivation::Bip44 { path } => {
                let derivation_path = DerivationPath::from_absolute_path_str(path)
                    .map_err(|error| anyhow::anyhow!("Invalid derivation path: {}", error))?;
                Keypair::from_seed_and_derivation_path(&seed, Some(derivation_path))
                    .map_err(|error| anyhow::anyhow!("BIP-44 keypair derivation failed: {}", error))
            }
            WalletDerivation::ImportedKey => unreachable!("returned above"),
        }
    }

    pub fn derivation_label(&self) -> &str {
        match &self.derivation {
            WalletDerivation::LegacySeed32 => "legacy_seed32",
            WalletDerivation::Bip44 { path } => path,
            WalletDerivation::ImportedKey => "imported_key",
        }
    }

    pub fn find_for_expected_address(
        phrase: &str,
        expected_address: &str,
    ) -> anyhow::Result<(Self, Keypair)> {
        let expected = Pubkey::from_str(expected_address)
            .map_err(|error| anyhow::anyhow!("Invalid expected Solana address: {}", error))?;
        let mnemonic = Mnemonic::from_str(phrase.trim())
            .map_err(|error| anyhow::anyhow!("Invalid mnemonic phrase: {}", error))?;

        let legacy = Self::legacy(&mnemonic);
        let keypair = legacy.derive_keypair()?;
        if keypair.pubkey() == expected {
            return Ok((legacy, keypair));
        }

        let mut paths = vec!["m/44'/501'".to_string()];
        for account in 0..AUTO_DISCOVERY_ACCOUNTS {
            paths.push(format!("m/44'/501'/{}'", account));
            paths.push(format!("m/44'/501'/{}'/0'", account));
        }
        for path in paths {
            let stored = Self {
                version: WALLET_SECRET_VERSION,
                mnemonic: mnemonic.to_string(),
                seed: None,
                derivation: WalletDerivation::Bip44 { path },
            };
            let keypair = stored.derive_keypair()?;
            if keypair.pubkey() == expected {
                return Ok((stored, keypair));
            }
        }

        Err(anyhow::anyhow!(
            "The phrase did not derive expected address {} using the legacy Manus scheme or standard Solana BIP-44 accounts 0..{}. Nothing was stored.",
            expected,
            AUTO_DISCOVERY_ACCOUNTS - 1
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn envelope_round_trip_preserves_legacy_derivation() {
        let mnemonic = Mnemonic::from_str(TEST_MNEMONIC).expect("mnemonic");
        let stored = StoredWalletSecret::legacy(&mnemonic);
        let expected_address = stored.derive_keypair().expect("derive").pubkey();
        let decoded =
            StoredWalletSecret::decode(&stored.encode().expect("encode")).expect("decode");
        assert_eq!(decoded.derivation, WalletDerivation::LegacySeed32);
        assert_eq!(
            decoded.derive_keypair().expect("derive").pubkey(),
            expected_address
        );
    }

    #[test]
    fn auto_discovers_standard_bip44_derivation() {
        let stored = StoredWalletSecret {
            version: WALLET_SECRET_VERSION,
            mnemonic: TEST_MNEMONIC.to_string(),
            seed: None,
            derivation: WalletDerivation::Bip44 {
                path: "m/44'/501'/0'/0'".to_string(),
            },
        };
        let expected = stored
            .derive_keypair()
            .expect("derive")
            .pubkey()
            .to_string();
        let (discovered, keypair) =
            StoredWalletSecret::find_for_expected_address(TEST_MNEMONIC, &expected)
                .expect("discover");
        assert_eq!(keypair.pubkey().to_string(), expected);
        assert_eq!(discovered.derivation, stored.derivation);
    }

    #[test]
    fn key_files_import_and_survive_storage() {
        use base64::Engine as _;
        let original = Keypair::new();
        let seed = &original.to_bytes()[..32];
        let json = serde_json::to_string(&original.to_bytes().to_vec()).unwrap();
        let mut der = PKCS8_ED25519.to_vec();
        der.extend_from_slice(seed);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(&der)
        );
        for file in [&json, &pem] {
            let stored = StoredWalletSecret::from_key_file(file).expect("import");
            let again = StoredWalletSecret::decode(&stored.encode().unwrap()).expect("decode");
            assert_eq!(again.derive_keypair().unwrap().pubkey(), original.pubkey());
            assert_eq!(again.derivation_label(), "imported_key");
        }
    }

    #[test]
    fn a_worker_key_made_by_node_imports() {
        // The key of RFC 8410, section 10.3, in the format that Node writes.
        let pem = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC\n-----END PRIVATE KEY-----";
        let key = StoredWalletSecret::from_key_file(pem)
            .unwrap()
            .derive_keypair()
            .unwrap();
        assert_eq!(
            hex::encode(key.pubkey().to_bytes()),
            "19bf44096984cdfe8541bac167dc3b96c85086aa30b6b6cb0c5c38ad703166e1"
        );
    }

    #[test]
    fn damaged_or_foreign_key_files_are_refused() {
        let mut mixed = Keypair::new().to_bytes().to_vec();
        mixed[32..].copy_from_slice(&Keypair::new().pubkey().to_bytes());
        for file in [
            serde_json::to_string(&mixed).unwrap(),
            "[1,2,3]".into(),
            "[]".into(),
            "".into(),
            TEST_MNEMONIC.into(),
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----"
                .into(),
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAw\n-----END PRIVATE KEY-----".into(),
        ] {
            assert!(StoredWalletSecret::from_key_file(&file).is_err(), "{file}");
        }
        assert!(StoredWalletSecret::decode(
            r#"{"version":1,"derivation":{"kind":"imported_key"},"seed":"00"}"#
        )
        .is_err());
    }

    #[test]
    fn address_mismatch_fails_closed() {
        let unexpected = Keypair::new().pubkey().to_string();
        let error = StoredWalletSecret::find_for_expected_address(TEST_MNEMONIC, &unexpected)
            .err()
            .expect("must reject mismatch");
        assert!(error.to_string().contains("Nothing was stored"));
    }
}
