//! A Python exit can be caught, suspended and re-raised just like other
//! exceptions. Its status is determined by the value type at construction.
//! Never reconstruct a numeric exit code from str(exception).
use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Exception {
    Error(String),
    Called(Rc<subprocess::Process>, Rc<str>),
    SystemExit(Exit),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Exit {
    None,
    Integer(i64),
    Boolean(bool),
    Message(String),
}

impl Exception {
    // Only the public string-returning boundaries discard exception type.
    pub fn into_text(self) -> String {
        match self {
            Self::Error(s) => s,
            other => other.to_string(),
        }
    }
    pub fn kind(&self) -> &str {
        match self {
            Self::Called(..) => "CalledProcessError",
            Self::Error(s) => s.split(':').next().unwrap(),
            Self::SystemExit(_) => "SystemExit",
        }
    }
    pub fn message(&self) -> String {
        match self {
            Self::Called(_, msg) => msg.to_string(),
            Self::Error(s) => s.split_once(": ").map_or("", |p| p.1).into(),
            Self::SystemExit(Exit::None) => String::new(),
            Self::SystemExit(Exit::Integer(i)) => i.to_string(),
            Self::SystemExit(Exit::Boolean(b)) => if *b { "True" } else { "False" }.into(),
            Self::SystemExit(Exit::Message(text)) => text.clone(),
        }
    }
}

impl From<String> for Exception {
    fn from(text: String) -> Self {
        Self::Error(text)
    }
}
impl From<&str> for Exception {
    fn from(text: &str) -> Self {
        Self::Error(text.into())
    }
}
impl core::fmt::Display for Exception {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Called(_, msg) => write!(f, "subprocess.CalledProcessError: {msg}"),
            Self::Error(s) => f.write_str(s),
            Self::SystemExit(Exit::None) => f.write_str("SystemExit"),
            Self::SystemExit(_) => write!(f, "SystemExit: {}", self.message()),
        }
    }
}
