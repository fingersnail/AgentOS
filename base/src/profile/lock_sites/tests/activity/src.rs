use crate::sync::IrqSpinLock;

pub(super) fn call(lock: &IrqSpinLock<()>) -> u32 {
    let line = line!() + 1;
    super::acquire(lock);
    line
}
