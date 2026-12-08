use alloc::{boxed::Box, vec::Vec};

use ml_kem::{
    Decapsulate, Encapsulate, Generate, KeyExport, TryKeyInit,
    ml_kem_768::{DecapsulationKey, EncapsulationKey},
};
use rustls::{
    Error, NamedGroup, PeerMisbehaved, ProtocolVersion,
    crypto::{
        ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup, ring::kx_group,
    },
    ffdhe_groups::FfdheGroup,
};
use zeroize::Zeroizing;

const MLKEM768_ENCAPSULATION_KEY_LEN: usize = 1184;
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
const X25519_LEN: usize = 32;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// The [X25519MLKEM768] key exchange for the *ring* provider.
///
/// [X25519MLKEM768]: https://www.rfc-editor.org/info/rfc10024
pub static X25519MLKEM768: &dyn SupportedKxGroup = &HybridKxGroup;

#[derive(Debug)]
struct HybridKxGroup;

impl SupportedKxGroup for HybridKxGroup {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let x25519 = kx_group::X25519.start()?;
        let ml_kem_768 =
            DecapsulationKey::try_generate().map_err(|_| Error::FailedToGetRandomBytes)?;
        let client_share = [
            ml_kem_768.encapsulation_key().to_bytes().as_slice(),
            x25519.pub_key(),
        ]
        .concat();

        Ok(Box::new(HybridKx {
            x25519,
            ml_kem_768,
            client_share,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (ml_kem_share, x25519_share) =
            split_share(client_share, MLKEM768_ENCAPSULATION_KEY_LEN)?;
        // `new_from_slice` runs the encapsulation key check of FIPS 203 section 7.2.
        let ml_kem_768 =
            EncapsulationKey::new_from_slice(ml_kem_share).map_err(|_| INVALID_KEY_SHARE)?;
        let x25519 = kx_group::X25519.start_and_complete(x25519_share)?;

        let (ciphertext, ml_kem_secret) = ml_kem_768.encapsulate();
        let ml_kem_secret = Zeroizing::new(ml_kem_secret);

        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: [ciphertext.as_slice(), &x25519.pub_key].concat(),
            secret: combine(&ml_kem_secret, &x25519.secret),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct HybridKx {
    x25519: Box<dyn ActiveKeyExchange>,
    ml_kem_768: DecapsulationKey,
    client_share: Vec<u8>,
}

impl ActiveKeyExchange for HybridKx {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
        let (ml_kem_share, x25519_share) = split_share(server_share, MLKEM768_CIPHERTEXT_LEN)?;
        let ml_kem_secret = Zeroizing::new(
            self.ml_kem_768
                .decapsulate_slice(ml_kem_share)
                .map_err(|_| INVALID_KEY_SHARE)?,
        );
        let x25519_secret = self.x25519.complete(x25519_share)?;

        Ok(combine(&ml_kem_secret, &x25519_secret))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.x25519.group(), self.x25519.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        server_share: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.x25519.complete(server_share)
    }

    fn pub_key(&self) -> &[u8] {
        &self.client_share
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

fn split_share(share: &[u8], ml_kem_len: usize) -> Result<(&[u8], &[u8]), Error> {
    share
        .split_at_checked(ml_kem_len)
        .filter(|(_, x25519)| x25519.len() == X25519_LEN)
        .ok_or(INVALID_KEY_SHARE)
}

fn combine(ml_kem_secret: &[u8], x25519_secret: &SharedSecret) -> SharedSecret {
    SharedSecret::from([ml_kem_secret, x25519_secret.secret_bytes()].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL_ORDER_X25519_SHARES: [[u8; X25519_LEN]; 2] = [[0; X25519_LEN], {
        let mut one = [0; X25519_LEN];
        one[0] = 1;
        one
    }];

    fn setup_client() -> Box<dyn ActiveKeyExchange> {
        X25519MLKEM768.start().unwrap()
    }

    #[test]
    fn both_sides_derive_the_same_secret() {
        let client = setup_client();
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();

        assert_eq!(server.group, NamedGroup::X25519MLKEM768);
        assert_eq!(client.pub_key().len(), 1216);
        assert_eq!(server.pub_key.len(), 1120);

        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes().len(), 64);
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[cfg(feature = "aws-lc-rs")]
    #[test]
    fn client_interoperates_with_aws_lc_rs_server() {
        let client = setup_client();
        let server = rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768
            .start_and_complete(client.pub_key())
            .unwrap();

        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[cfg(feature = "aws-lc-rs")]
    #[test]
    fn server_interoperates_with_aws_lc_rs_client() {
        let client = rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768
            .start()
            .unwrap();
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();

        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn x25519_component_completes_against_a_classical_server() {
        let client = setup_client();
        let (group, x25519_share) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);

        let server = kx_group::X25519.start_and_complete(x25519_share).unwrap();

        let client_secret = client.complete_hybrid_component(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn is_usable_only_for_tls13() {
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
    }

    #[test]
    fn server_rejects_client_share_of_wrong_length() {
        let client = setup_client();
        let share = client.pub_key();

        for malformed in [&share[..share.len() - 1], &[share, &[0]].concat(), &[]] {
            assert_eq!(
                X25519MLKEM768.start_and_complete(malformed).err(),
                Some(INVALID_KEY_SHARE)
            );
        }
    }

    #[test]
    fn client_rejects_server_share_of_wrong_length() {
        let server_share = X25519MLKEM768
            .start_and_complete(setup_client().pub_key())
            .unwrap()
            .pub_key;

        for malformed in [
            &server_share[..server_share.len() - 1],
            &[&server_share[..], &[0]].concat(),
            &[],
        ] {
            assert_eq!(
                setup_client().complete(malformed).err(),
                Some(INVALID_KEY_SHARE)
            );
        }
    }

    #[test]
    fn server_rejects_encapsulation_key_coefficient_of_modulus_or_above() {
        let client = setup_client();

        for (coefficient, expected) in [
            (3328_u16, None),
            (3329, Some(INVALID_KEY_SHARE)),
            (4095, Some(INVALID_KEY_SHARE)),
        ] {
            // The first 12-bit coefficient is the first byte and the low nibble of the second.
            let [low, high] = coefficient.to_le_bytes();
            let mut share = client.pub_key().to_vec();
            share[0] = low;
            share[1] = (share[1] & 0xf0) | high;

            assert_eq!(
                X25519MLKEM768.start_and_complete(&share).err(),
                expected,
                "coefficient {coefficient}"
            );
        }
    }

    #[test]
    fn client_rejects_x25519_share_of_small_order() {
        for x25519_share in SMALL_ORDER_X25519_SHARES {
            let client = setup_client();
            let mut server_share = X25519MLKEM768
                .start_and_complete(client.pub_key())
                .unwrap()
                .pub_key;
            server_share[MLKEM768_CIPHERTEXT_LEN..].copy_from_slice(&x25519_share);

            assert_eq!(
                client.complete(&server_share).err(),
                Some(INVALID_KEY_SHARE)
            );
        }
    }

    #[test]
    fn server_rejects_x25519_share_of_small_order() {
        let client = setup_client();
        assert!(X25519MLKEM768.start_and_complete(client.pub_key()).is_ok());

        for x25519_share in SMALL_ORDER_X25519_SHARES {
            let mut share = client.pub_key().to_vec();
            share[MLKEM768_ENCAPSULATION_KEY_LEN..].copy_from_slice(&x25519_share);

            assert_eq!(
                X25519MLKEM768.start_and_complete(&share).err(),
                Some(INVALID_KEY_SHARE)
            );
        }
    }
}
