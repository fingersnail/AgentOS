use alloc::{collections::BTreeMap, string::String};
use core::ops::Range;
use iface_platform::BootConfig;

pub struct Settings {
    input: String,
    fields: BTreeMap<String, Range<usize>>,
}

fn identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

pub(crate) fn parameter_name(name: &str) -> bool {
    name.split('.').all(|part| {
        part.starts_with(|c: char| c.is_ascii_lowercase())
            && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

fn content(raw: &str) -> Option<&str> {
    let line = raw
        .strip_suffix('\n')
        .map_or(raw, |s| s.strip_suffix('\r').unwrap_or(s));
    (!line.chars().any(char::is_control)).then_some(line)
}

impl Settings {
    pub(crate) fn mechanisms(&self) -> impl Iterator<Item = (&str, &str)> {
        self.fields
            .iter()
            .filter(|(name, _)| name.starts_with("agentos."))
            .map(|(name, range)| (name.as_str(), &self.input[range.clone()]))
    }

    pub fn parse(input: String) -> Option<Self> {
        let mut fields = BTreeMap::new();
        let mut lines = input.split_inclusive('\n');
        let mut offset = 0;
        while let Some(raw) = lines.next() {
            let start = offset;
            offset += raw.len();
            let line = content(raw)?;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, range) = if let Some((name, _)) = line.split_once('=') {
                (name, start + name.len() + 1..start + line.len())
            } else {
                let (name, tag) = line.split_once("<<")?;
                if !identifier(tag) {
                    return None;
                }
                let start = offset;
                let end = loop {
                    let next = lines.next()?;
                    let end = offset;
                    offset += next.len();
                    if content(next)? == tag {
                        break end;
                    }
                };
                (name, start..end)
            };
            if !(identifier(name) || parameter_name(name))
                || (name == "profile" && iface_platform::parameters::Profile::parse(&input[range.clone()]).is_none())
                || fields.insert(name.into(), range).is_some()
            {
                return None;
            }
        }
        Some(Self { input, fields })
    }
}
impl BootConfig for Settings {
    fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .get(name)
            .map(|range| &self.input[range.clone()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_unique_and_values_are_verbatim() {
        let cfg = Settings::parse("# config\r\nA= x=y \r\nB2_=\n".into()).unwrap();
        assert_eq!(cfg.get("A"), Some(" x=y "));
        assert_eq!(cfg.get("B2_"), Some(""));
        assert_eq!(cfg.get("MISSING"), None);
        let block = Settings::parse("CERT<<END\r\nline1\r\nline2\r\nEND\r\nB=3".into()).unwrap();
        assert_eq!(block.get("CERT"), Some("line1\r\nline2\r\n"));
        assert_eq!(block.get("B"), Some("3"));
        for bad in [
            "A=1\nA=2",
            "missing",
            ".bad=x",
            "agentos..swap=1",
            "agentos.Bad=1",
            "profile=unknown",
            "1A=x",
            "A=x\0y",
            "C<<END\na",
            "C<<END\nEND\nC=x",
        ] {
            assert!(Settings::parse(bad.into()).is_none());
        }
    }

    #[test]
    fn profile_and_namespaced_parameters_use_the_same_table() {
        use iface_platform::parameters::Profile;
        for (name, expected) in [("cpu", Profile::Cpu), ("locks", Profile::Locks), ("heap", Profile::Heap)] {
            let cfg = Settings::parse(alloc::format!("profile={name}\nagentos.swap=0\ntransport.queue.depth=16")).unwrap();
            assert_eq!(cfg.profile(), Some(expected));
            assert_eq!(cfg.get("transport.queue.depth"), Some("16"));
            assert_eq!(cfg.mechanisms().collect::<alloc::vec::Vec<_>>(), [("agentos.swap", "0")]);
        }
    }
}
