use crate::{boot_config::Settings, sync::ThreadLock};
use alloc::{collections::BTreeMap, string::String};
use iface_platform::{Locked, MechanismSwitches, SwitchError};

pub(crate) struct Switches {
    requested: BTreeMap<String, bool>,
    defaults: ThreadLock<BTreeMap<String, bool>>,
}

fn valid_name(name: &str) -> bool {
    name.starts_with("agentos.") && crate::boot_config::parameter_name(name)
}

impl Switches {
    fn new(config: &Settings) -> Result<Self, SwitchError> {
        let mut requested = BTreeMap::new();
        for (name, text) in config.mechanisms() {
            let value = match text {
                "0" => false,
                "1" => true,
                _ => return Err(SwitchError::InvalidValue(name.into())),
            };
            requested.insert(name.into(), value);
        }
        Ok(Self {
            requested,
            defaults: ThreadLock::new(BTreeMap::new()),
        })
    }

    fn validate(&self, defaults: &BTreeMap<String, bool>) -> Result<(), SwitchError> {
        if let Some(name) = self.requested.keys().find(|k| !defaults.contains_key(*k)) {
            return Err(SwitchError::Unknown(name.clone()));
        }
        Ok(())
    }
}

impl MechanismSwitches for Switches {
    fn register(&self, name: &str, default: bool) -> Result<bool, SwitchError> {
        if !valid_name(name) {
            return Err(SwitchError::InvalidName(name.into()));
        }
        self.defaults.with(|defaults| {
            let original = defaults.entry(name.into()).or_insert(default);
            if *original != default {
                return Err(SwitchError::ConflictingDefault(name.into()));
            }
            Ok(self.requested.get(name).copied().unwrap_or(default))
        })
    }

    fn enabled(&self, name: &str) -> Result<bool, SwitchError> {
        self.defaults.with(|defaults| {
            let default = defaults
                .get(name)
                .ok_or_else(|| SwitchError::Unknown(name.into()))?;
            Ok(*self.requested.get(name).unwrap_or(default))
        })
    }

    fn overrides(&self) -> Result<BTreeMap<String, u8>, SwitchError> {
        self.defaults.with(|defaults| self.validate(defaults))?;
        Ok(self
            .requested
            .iter()
            .map(|(k, v)| (k.clone(), u8::from(*v)))
            .collect())
    }

    fn effective(&self) -> Result<BTreeMap<String, u8>, SwitchError> {
        self.defaults.with(|defaults| {
            self.validate(defaults)?;
            Ok(defaults
                .iter()
                .map(|(k, v)| (k.clone(), u8::from(*self.requested.get(k).unwrap_or(v))))
                .collect())
        })
    }
}

#[cfg(target_os = "none")]
pub(crate) fn install(registry: &mut agent_assembly::Registry, config: &Settings) {
    use alloc::sync::Arc;
    let switches =
        Switches::new(config).unwrap_or_else(|e| panic!("invalid mechanism configuration: {e:?}"));
    if !switches.requested.is_empty() {
        registry.before_run(|r| {
            if let Err(SwitchError::Unknown(name)) =
                r.require::<Arc<dyn MechanismSwitches>>().overrides()
            {
                panic!("unregistered mechanism switch: {name}");
            }
        });
    }
    registry.provide::<Arc<dyn MechanismSwitches>>(Arc::new(switches));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<Switches, SwitchError> {
        Switches::new(&Settings::parse(input.into()).unwrap())
    }

    #[test]
    fn defaults_and_explicit_overrides_are_distinct() {
        let s = parse("agentos.new_mode=1\n").unwrap();
        assert!(!s.register("agentos.fallback", false).unwrap());
        assert!(s.register("agentos.new_mode", false).unwrap());
        assert!(s.register("agentos.new_mode", false).unwrap());
        assert_eq!(
            s.register("agentos.new_mode", true),
            Err(SwitchError::ConflictingDefault("agentos.new_mode".into()))
        );
        assert!(s.enabled("agentos.new_mode").unwrap());
        assert_eq!(
            s.overrides().unwrap(),
            BTreeMap::from([("agentos.new_mode".into(), 1)])
        );
        assert_eq!(s.effective().unwrap().get("agentos.fallback"), Some(&0));
    }

    #[test]
    fn other_boot_parameters_do_not_select_mechanisms() {
        let s = parse("profile=locks\nnet.route=local").unwrap();
        assert!(s.register("agentos.model_io", true).unwrap());
        assert!(s.overrides().unwrap().is_empty());
    }

    #[test]
    fn unknown_keys_values_and_bad_names_report_errors() {
        let s = parse("agentos.typo=0\n").unwrap();
        assert_eq!(s.effective(), Err(SwitchError::Unknown("agentos.typo".into())));
        assert_eq!(
            s.enabled("agentos.typo"),
            Err(SwitchError::Unknown("agentos.typo".into()))
        );
        assert!(matches!(
            s.register("typo", true),
            Err(SwitchError::InvalidName(_))
        ));
        assert!(matches!(
            parse("agentos.swap=off"),
            Err(SwitchError::InvalidValue(_))
        ));
        let full = parse("").unwrap();
        assert!(full.register("agentos.swap", true).unwrap());
        assert!(full.overrides().unwrap().is_empty());
    }
}
