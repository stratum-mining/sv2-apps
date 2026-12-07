//! Reading the `user_identity` TLV of extension 0x0002 (worker-specific hashrate tracking).

use stratum_core::{
    extensions_sv2::{
        EXTENSION_TYPE_WORKER_HASHRATE_TRACKING, TLV_FIELD_TYPE_USER_IDENTITY, UserIdentity,
    },
    parsers_sv2::{ParserError, Tlv, TlvField},
};

/// Returns the [`UserIdentity`] of extension 0x0002 that the TLV fields of a message carry, if
/// any.
///
/// Fails if any `user_identity` TLV among them does not hold a valid [`UserIdentity`], which
/// makes the message malformed. When there are several, the first one is returned.
pub fn user_identity_from_tlvs(
    tlv_fields: Option<&[Tlv]>,
) -> Result<Option<UserIdentity>, ParserError> {
    let mut first = None;
    for tlv in tlv_fields.unwrap_or_default() {
        if tlv.r#type.extension_type == EXTENSION_TYPE_WORKER_HASHRATE_TRACKING
            && tlv.r#type.field_type == TLV_FIELD_TYPE_USER_IDENTITY
        {
            let user_identity = UserIdentity::from_tlv(tlv)?;
            first.get_or_insert(user_identity);
        }
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tlv(field_type: u8, value: &[u8]) -> Tlv {
        Tlv::new(
            EXTENSION_TYPE_WORKER_HASHRATE_TRACKING,
            field_type,
            value.to_vec(),
        )
        .unwrap()
    }

    #[test]
    fn returns_the_user_identity_when_there_is_one() {
        assert!(user_identity_from_tlvs(None).unwrap().is_none());

        let other_field = tlv(TLV_FIELD_TYPE_USER_IDENTITY + 1, b"not a user identity");
        assert!(
            user_identity_from_tlvs(Some(&[other_field.clone()]))
                .unwrap()
                .is_none()
        );

        let tlvs = [other_field, tlv(TLV_FIELD_TYPE_USER_IDENTITY, b"worker")];
        let user_identity = user_identity_from_tlvs(Some(&tlvs)).unwrap().unwrap();
        assert_eq!(user_identity.as_bytes(), b"worker");
    }

    #[test]
    fn fails_on_any_invalid_user_identity() {
        let valid = tlv(TLV_FIELD_TYPE_USER_IDENTITY, b"worker");
        let too_long = tlv(TLV_FIELD_TYPE_USER_IDENTITY, &[b'a'; 33]);

        assert!(user_identity_from_tlvs(Some(&[too_long.clone()])).is_err());
        for not_printable in [&b"w\xc3\xb6rker"[..], b"w\trker", b"w\x7frker"] {
            let tlvs = [tlv(TLV_FIELD_TYPE_USER_IDENTITY, not_printable)];
            assert!(user_identity_from_tlvs(Some(&tlvs)).is_err());
        }
        assert!(user_identity_from_tlvs(Some(&[valid, too_long])).is_err());
    }
}
