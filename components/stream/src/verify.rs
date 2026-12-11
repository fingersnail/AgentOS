use crate::{ir::*, parse};
use alloc::{collections::BTreeMap, format, vec};
use iface_environment::{Binding, EnvironmentError, Environments, Target};
use iface_object::ObjectId;

pub(crate) fn control_flow(code: &[Instruction]) -> Result<(), Diagnostic> {
    let last = code.last().expect("decoder checked nonempty entry");
    if !last.op.transfers()
        && !matches!(
            last.op,
            Op::Jump {
                condition: None,
                ..
            }
        )
    {
        return Err(Diagnostic::new(last.line, FALLTHROUGH_REASON));
    }
    let mut pending = vec![0];
    let mut seen = vec![false; code.len()];
    while let Some(pc) = pending.pop() {
        if core::mem::replace(&mut seen[pc], true) {
            continue;
        }
        let op = &code[pc].op;
        if op.transfers() {
            return Ok(());
        }
        if let Op::Jump { condition, target } = op {
            pending.push(*target as usize);
            if condition.is_none() {
                continue;
            }
        }
        pending.push(pc + 1);
    }
    Err(Diagnostic::new(code[0].line, "No exit or return is reachable from the entrance"))
}

pub(crate) fn binding_state(
    required: &NameUse,
    binding: Option<&Binding>,
) -> Result<BindingState, Diagnostic> {
    let Some(binding) = binding else {
        return Ok(BindingState::Open(None));
    };
    if binding.name != required.name {
        return Err(Diagnostic::new(
            required.line,
            format!("Slot number {} corresponds to a name that does not match {}", binding.slot, required.name),
        ));
    }
    match (&required.expected, &binding.target) {
        (_, Target::Open(kind)) if *kind == required.expected.kind() => {
            Ok(BindingState::Open(Some(binding.slot)))
        }
        (Expected::Region, Target::Region(region)) => Ok(BindingState::Region {
            slot: binding.slot,
            length: region.length,
        }),
        (Expected::Interface(types), Target::Interface(interface)) => {
            if types.matches(&interface.signature) {
                return Ok(BindingState::Interface(binding.slot));
            }
            Err(Diagnostic::new(
                required.line,
                format!("The parameters or return type of interface {} do not match the binding signature", required.name),
            ))
        }
        _ => Err(Diagnostic::new(
            required.line,
            format!("Environment name {} has conflicting region/activity type", required.name),
        )),
    }
}

fn check_bounds(fragment: &mut VerifiedFragment) -> Result<(), Diagnostic> {
    for site in &mut fragment.memory {
        let Offset::Constant(offset) = site.offset else {
            continue;
        };
        let name = &fragment.names[site.name];
        site.bounds = match name.state {
            BindingState::Region { length, .. } => {
                // The decoder has already ruled out overflow, even for open names.
                let end = offset + u64::from(site.width);
                if end > length {
                    return Err(Diagnostic::new(
                        fragment.code[site.pc as usize].line,
                        format!(
                            "The range [{offset}, {end}) of area {} exceeds length {length}",
                            name.name
                        ),
                    ));
                }
                BoundsCheck::Proven
            }
            _ => BoundsCheck::AtBinding,
        };
    }
    Ok(())
}

pub(crate) fn index_bindings(bindings: &[Binding]) -> Result<BTreeMap<&str, &Binding>, Diagnostic> {
    let mut snapshot = BTreeMap::new();
    for binding in bindings {
        if snapshot.insert(binding.name.as_str(), binding).is_some() {
            return Err(Diagnostic::new(
                1,
                format!("Duplicate binding name {} in snapshot", binding.name),
            ));
        }
    }
    Ok(snapshot)
}

/// Verify against a read-only snapshot. Missing names are returned as Open(None).
pub fn verify(text: &str, bindings: &[Binding]) -> Result<VerifiedFragment, Diagnostic> {
    verify_snapshot(text, bindings).map_err(|e| e.in_source(text))
}

fn verify_snapshot(text: &str, bindings: &[Binding]) -> Result<VerifiedFragment, Diagnostic> {
    let mut fragment = parse::decode(text)?;
    let snapshot = index_bindings(bindings)?;
    for name in &mut fragment.names {
        name.state = binding_state(name, snapshot.get(name.name.as_str()).copied())?;
    }
    check_bounds(&mut fragment)?;
    Ok(fragment)
}

fn resolve_names(
    text: &str,
    lookup: impl Fn(&NameUse) -> Result<Option<Binding>, EnvironmentError>,
    declare: impl Fn(&NameUse) -> Result<Binding, EnvironmentError>,
) -> Result<VerifiedFragment, Diagnostic> {
    let mut fragment = parse::decode(text)?;
    let error = |name: &NameUse, e| {
        Diagnostic::new(
            name.line,
            format!("Parse environment name {} failed ({e:?})", name.name),
        )
    };
    for name in &mut fragment.names {
        let binding = lookup(name).map_err(|e| error(name, e))?;
        name.state = binding_state(name, binding.as_ref())?;
    }
    check_bounds(&mut fragment)?;
    // Only valid submissions can introduce names. declare is idempotent; a
    // concurrent declaration may already have installed a target, so recheck it.
    for name in &mut fragment.names {
        if name.state == BindingState::Open(None) {
            let binding = declare(name).map_err(|e| error(name, e))?;
            name.state = binding_state(name, Some(&binding))?;
        }
    }
    check_bounds(&mut fragment)?;
    Ok(fragment)
}

/// Submit-time name resolution. The environment owns stable slots and open entries.
pub fn verify_in_environment(
    text: &str,
    environment: &ObjectId,
    bindings: &dyn Environments,
) -> Result<VerifiedFragment, Diagnostic> {
    resolve_names(
        text,
        |name| match bindings.find(environment, &name.name) {
            Ok(slot) => bindings.resolve(environment, slot).map(Some),
            Err(EnvironmentError::Unknown) => Ok(None),
            Err(e) => Err(e),
        },
        |name| {
            let slot = bindings.declare(environment, &name.name, name.expected.kind(), None)?;
            bindings.resolve(environment, slot)
        },
    )
    .map_err(|e| e.in_source(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use iface_environment::TargetKind;

    #[test]
    fn declarations_follow_complete_preflight_and_recheck_the_actual_slot() {
        let submitted = ".entry e\ne:\nmov r8,[missing+0]\nmov r9,[present+1]\nret";
        let present = crate::tests::region("present", 12, 8);
        let look = |name: &NameUse| Ok((name.name == "present").then(|| present.clone()));
        let declarations = Cell::new(0);
        let install = |name: &NameUse| {
            declarations.set(declarations.get() + 1);
            Ok(Binding {
                name: name.name.clone(),
                path: None,
                slot: 7,
                target: Target::Open(TargetKind::Region),
            })
        };
        assert_eq!(resolve_names(submitted, look, install).unwrap_err().line, 4);
        assert_eq!(declarations.get(), 0);
        let valid = submitted.replace("present+1", "present+0");
        let f = resolve_names(&valid, look, install).unwrap();
        assert_eq!(f.names()[0].state, BindingState::Open(Some(7)));
        assert_eq!(declarations.get(), 1);
        // Another submitter filled the slot before our declaration returned.
        assert_eq!(
            resolve_names(&valid, look, |n| Ok(crate::tests::region(&n.name, 7, 3)))
                .unwrap_err()
                .line,
            3
        );
    }
}
