//! TLS 1.3 record framing stays in rustls. Only authenticated AES-GCM is dispatched.
use alloc::boxed::Box;
use rustls::crypto::cipher::{
    self, AeadKey, InboundOpaqueMessage, InboundPlainMessage, Iv, MessageDecrypter,
    MessageEncrypter, Nonce, OutboundOpaqueMessage, OutboundPlainMessage, PrefixedPayload,
    Tls13AeadAlgorithm,
};
use rustls::{ConnectionTrafficSecrets, ContentType, Error, ProtocolVersion};

pub(super) struct AesGcm(pub &'static dyn Tls13AeadAlgorithm);
struct Cipher {
    schedule: agent_base::crypto::AesGcm,
    iv: Iv,
}

impl Tls13AeadAlgorithm for AesGcm {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        if let Some(schedule) = agent_base::crypto::AesGcm::new(key.as_ref()) {
            agent_base::timing::mark("tls.aesni", key.as_ref().len() as u64, 1);
            Box::new(Cipher { schedule, iv })
        } else {
            self.0.encrypter(key, iv)
        }
    }
    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        if let Some(schedule) = agent_base::crypto::AesGcm::new(key.as_ref()) {
            agent_base::timing::mark("tls.aesni", key.as_ref().len() as u64, 0);
            Box::new(Cipher { schedule, iv })
        } else {
            self.0.decrypter(key, iv)
        }
    }
    fn key_len(&self) -> usize {
        self.0.key_len()
    }
    fn extract_keys(
        &self,
        key: AeadKey,
        iv: Iv,
    ) -> Result<ConnectionTrafficSecrets, cipher::UnsupportedOperationError> {
        match self.key_len() {
            16 => Ok(ConnectionTrafficSecrets::Aes128Gcm { key, iv }),
            32 => Ok(ConnectionTrafficSecrets::Aes256Gcm { key, iv }),
            _ => Err(cipher::UnsupportedOperationError),
        }
    }
}

const TAG_LEN: usize = 16;
impl MessageEncrypter for Cipher {
    fn encrypt(
        &mut self,
        msg: OutboundPlainMessage<'_>,
        seq: u64,
    ) -> Result<OutboundOpaqueMessage, Error> {
        let total = self.encrypted_payload_len(msg.payload.len());
        let mut payload = PrefixedPayload::with_capacity(total);
        payload.extend_from_chunks(&msg.payload);
        payload.extend_from_slice(&msg.typ.to_array());
        let mut tag = [0; TAG_LEN];
        if !self.schedule.record(
            true,
            &Nonce::new(&self.iv, seq).0,
            &cipher::make_tls13_aad(total),
            payload.as_mut(),
            &mut tag,
        ) {
            return Err(Error::EncryptError);
        }
        payload.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(
            ContentType::ApplicationData,
            ProtocolVersion::TLSv1_2,
            payload,
        ))
    }
    fn encrypted_payload_len(&self, len: usize) -> usize {
        len + 1 + TAG_LEN
    }
}
impl MessageDecrypter for Cipher {
    fn decrypt<'a>(
        &mut self,
        mut msg: InboundOpaqueMessage<'a>,
        seq: u64,
    ) -> Result<InboundPlainMessage<'a>, Error> {
        let total = msg.payload.len();
        let length = total.checked_sub(TAG_LEN).ok_or(Error::DecryptError)?;
        let (body, mac) = msg.payload.split_at_mut(length);
        let mut tag = [0; TAG_LEN];
        tag.copy_from_slice(mac);
        if !self.schedule.record(
            false,
            &Nonce::new(&self.iv, seq).0,
            &cipher::make_tls13_aad(total),
            body,
            &mut tag,
        ) {
            return Err(Error::DecryptError);
        }
        msg.payload.truncate(length);
        msg.into_tls13_unpadded_message()
    }
}
