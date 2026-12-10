use alloc::{format, string::String, vec, vec::Vec};
use iface_http::Headers;
use iface_platform::BootConfig;

use crate::scheduler::Policy;

/// A diagnostic safe to report to the caller. Never includes a boot value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigError(&'static str, &'static str);

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} {}", self.0, self.1)
    }
}

/// Resolve an explicitly configured provider before considering an embedding default.
pub fn settings(
    config: Option<&dyn BootConfig>,
    fallback: Option<Endpoint>,
    memory_capacity: impl FnOnce() -> usize,
) -> Result<Option<(Endpoint, Policy)>, ConfigError> {
    let configured = config.map(Endpoint::parse).transpose()?.flatten();
    let Some(endpoint) = configured.or(fallback) else {
        return Ok(None);
    };
    let policy = Policy::parse(config, memory_capacity)?;
    Ok(Some((endpoint, policy)))
}

impl Policy {
    fn parse(
        config: Option<&dyn BootConfig>,
        memory_capacity: impl FnOnce() -> usize,
    ) -> Result<Self, ConfigError> {
        let number = |key: &'static str| {
            config
                .and_then(|c| c.get(key))
                .map(|s| {
                    s.parse::<u64>()
                        .map_err(|_| ConfigError(key, "must be a nonnegative integer"))
                })
                .transpose()
        };
        let count = |key| {
            number(key)?
                .map(|n| {
                    usize::try_from(n)
                        .map_err(|_| ConfigError(key, "is too large for this platform"))
                })
                .transpose()
        };
        let positive_count = |key| match count(key)? {
            Some(0) => Err(ConfigError(key, "must be greater than zero")),
            value => Ok(value),
        };
        let duration = |key| {
            number(key)?
                .map(|ms| {
                    ms.checked_mul(1_000_000)
                        .ok_or(ConfigError(key, "is too large to express in nanoseconds"))
                })
                .transpose()
        };
        let mut policy = Self::default();
        policy.capacity = positive_count("MODEL_QUEUE_LIMIT")?.unwrap_or_else(memory_capacity);
        policy.in_flight = positive_count("MODEL_IN_FLIGHT")?.unwrap_or(policy.in_flight);
        policy.timeout_ns = duration("MODEL_TIMEOUT_MS")?.unwrap_or(policy.timeout_ns);
        policy.requests_per_minute = number("MODEL_REQUESTS_PER_MINUTE")?.unwrap_or(0);
        policy.tokens_per_minute = number("MODEL_TOKENS_PER_MINUTE")?.unwrap_or(0);
        policy.idle_limit = count("MODEL_IDLE_LIMIT")?.unwrap_or(policy.in_flight);
        policy.idle_ns = duration("MODEL_IDLE_MS")?.unwrap_or(policy.idle_ns);
        Ok(policy)
    }
}

/// The private boot value crosses the provider boundary only as a header.
pub struct Endpoint {
    pub target: String,
    pub model: String,
    bearer: Vec<u8>,
}
impl Endpoint {
    pub fn parse(c: &dyn BootConfig) -> Result<Option<Self>, ConfigError> {
        let Some(base) = c.get("MODEL_BASE_URL").filter(|s| !s.is_empty()) else {
            if ["MODEL_NAME", "MODEL_API_KEY"]
                .iter()
                .any(|k| c.get(k).is_some_and(|v| !v.is_empty()))
            {
                return Err(ConfigError(
                    "MODEL_BASE_URL",
                    "is required when configuring a model",
                ));
            }
            return Ok(None);
        };
        let model = c
            .get("MODEL_NAME")
            .filter(|s| !s.is_empty())
            .ok_or(ConfigError("MODEL_NAME", "is required with MODEL_BASE_URL"))?;
        let key = c.get("MODEL_API_KEY").unwrap_or("");
        let base = base.trim_end_matches('/');
        let rest = base
            .strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))
            .ok_or(ConfigError(
                "MODEL_BASE_URL",
                "must start with http:// or https://",
            ))?;
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty()
            || authority.contains('@')
            || base.contains(['?', '#'])
            || base.bytes().any(|b| b.is_ascii_control() || b == b' ')
        {
            return Err(ConfigError(
                "MODEL_BASE_URL",
                "must contain a host and no user information, query, fragment or whitespace",
            ));
        }
        if !key.is_empty() && !base.starts_with("https://") {
            return Err(ConfigError(
                "MODEL_API_KEY",
                "requires an HTTPS MODEL_BASE_URL",
            ));
        }
        if !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ConfigError(
                "MODEL_API_KEY",
                "must contain only printable non-space ASCII characters",
            ));
        }
        let target = if base.ends_with("/chat/completions") {
            base.into()
        } else {
            format!("{base}/chat/completions")
        };
        Ok(Some(Self {
            target,
            model: model.into(),
            bearer: key.as_bytes().to_vec(),
        }))
    }
    pub fn authenticated(&self) -> bool {
        !self.bearer.is_empty()
    }
    pub fn headers(&self) -> Headers {
        if self.bearer.is_empty() {
            return vec![];
        }
        let mut bytes = b"Bearer ".to_vec();
        bytes.extend_from_slice(&self.bearer);
        vec![("Authorization".into(), bytes)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    struct Values<'a>(&'a [(&'a str, &'a str)]);

    impl BootConfig for Values<'_> {
        fn get(&self, key: &str) -> Option<&str> {
            self.0
                .iter()
                .find_map(|&(name, value)| (name == key).then_some(value))
        }
    }

    fn fallback() -> Option<Endpoint> {
        let values = Values(&[
            ("MODEL_BASE_URL", "http://localhost/v1"),
            ("MODEL_NAME", "local"),
        ]);
        Endpoint::parse(&values).unwrap()
    }

    #[test]
    fn explicit_model_settings_take_precedence_over_embedding_defaults() {
        let empty = Values(&[]);
        assert!(settings(Some(&empty), None, || 32).unwrap().is_none());
        let (endpoint, _) = settings(Some(&empty), fallback(), || 32).unwrap().unwrap();
        assert_eq!(endpoint.target, "http://localhost/v1/chat/completions");

        let partial = Values(&[("MODEL_NAME", "requested")]);
        let error = settings(Some(&partial), fallback(), || 32).err().unwrap();
        assert!(error.to_string().contains("MODEL_BASE_URL"));

        let complete = Values(&[
            (
                "MODEL_BASE_URL",
                "https://provider.example/v1/chat/completions/",
            ),
            ("MODEL_NAME", "requested"),
            ("MODEL_IN_FLIGHT", "2"),
        ]);
        let (endpoint, policy) = settings(Some(&complete), fallback(), || 128)
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.model, "requested");
        assert_eq!(
            endpoint.target,
            "https://provider.example/v1/chat/completions"
        );
        assert!(!endpoint.authenticated());
        assert_eq!(
            (policy.capacity, policy.in_flight, policy.idle_limit),
            (128, 2, 2)
        );
    }

    #[test]
    fn overflowing_deadline_reports_the_setting() {
        let values = Values(&[("MODEL_TIMEOUT_MS", "18446744073709551615")]);
        let error = settings(Some(&values), fallback(), || 32).err().unwrap();
        assert!(error.to_string().contains("MODEL_TIMEOUT_MS"));
    }
}
