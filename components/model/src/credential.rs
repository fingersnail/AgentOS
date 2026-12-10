use alloc::{string::String, vec::Vec};
use iface_http::Headers;
use iface_model::ModelError;

/// Reject reflected credentials before publishing any chunk containing them.
/// Hold a possible matching suffix between adjacent text deltas.
pub(crate) struct Credential {
    key: Vec<u8>,
    held: String,
}
impl Credential {
    pub fn from_headers(headers: &Headers) -> Self {
        let key = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| v.strip_prefix(b"Bearer "))
            .unwrap_or_default()
            .to_vec();
        Self {
            key,
            held: String::new(),
        }
    }
    pub fn is_configured(&self) -> bool {
        !self.key.is_empty()
    }
    pub fn check(&self, text: &str) -> Result<(), ModelError> {
        if !self.key.is_empty()
            && text
                .as_bytes()
                .windows(self.key.len())
                .any(|w| w == self.key)
        {
            Err(ModelError::InvalidResponse)
        } else {
            Ok(())
        }
    }
    pub fn text(&mut self, delta: String) -> Result<String, ModelError> {
        if self.key.is_empty() {
            return Ok(delta);
        }
        let mut text = if self.held.is_empty() {
            delta
        } else {
            self.held.push_str(&delta);
            core::mem::take(&mut self.held)
        };
        self.check(&text)?;
        let n = (1..=text.len().min(self.key.len() - 1))
            .rev()
            .find(|&n| {
                text.as_bytes().ends_with(&self.key[..n]) && text.is_char_boundary(text.len() - n)
            })
            .unwrap_or(0);
        if n != 0 {
            self.held = text.split_off(text.len() - n);
        }
        Ok(text)
    }
    pub fn end(&mut self) -> String {
        core::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn blocks_a_reflected_bearer_at_every_split_and_releases_ordinary_suffixes() {
        let key = "sentinel-123";
        let headers = vec![(
            "Authorization".into(),
            alloc::format!("Bearer {key}").into_bytes(),
        )];
        for at in 0..key.len() {
            let mut c = Credential::from_headers(&headers);
            assert_eq!(c.text(alloc::format!("答{}", &key[..at])).unwrap(), "答");
            assert_eq!(c.text(key[at..].into()), Err(ModelError::InvalidResponse));
        }
        let mut c = Credential::from_headers(&headers);
        assert_eq!(c.text("test se".into()).unwrap(), "test ");
        assert_eq!(c.end(), "se");
    }
}
